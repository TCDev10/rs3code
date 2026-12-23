use super::process::{string, Instance};
use super::status;
use crate::auth::{iso, now_ms};
use crate::rpc::{failure, success, Out, ReqId};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const API: &str = "https://api.anthropic.com";

#[derive(Default)]
pub(super) struct Claims {
    accounts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<HashMap<String, String>>>>>,
}

fn valid_grant(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

fn credits(block: &Value, now: i64) -> Option<Value> {
    if block["eligible"] != true {
        return None;
    }
    let live: Vec<_> = block["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|grant| {
            let id = string(grant, "id").filter(|id| valid_grant(id))?;
            let count = grant["resets_left"].as_u64()?;
            if grant["paused"] == true || grant["usable_now"] != true {
                return None;
            }
            let expires = if grant["ends_at"].is_null() {
                None
            } else {
                let time = chrono::DateTime::parse_from_rfc3339(grant["ends_at"].as_str()?)
                    .ok()?
                    .timestamp_millis();
                if time <= now {
                    return None;
                }
                Some(iso(time))
            };
            let kind = if grant["gives_back_weekly"] == true {
                "fable"
            } else {
                match grant["type"].as_str() {
                    Some(kind @ ("session" | "weekly" | "full")) => kind,
                    _ => match grant["clears"].as_array() {
                        Some(clears)
                            if !clears.is_empty() && clears.iter().all(|v| v == "five_hour") =>
                        {
                            "session"
                        }
                        Some(clears)
                            if !clears.is_empty() && clears.iter().all(|v| v != "five_hour") =>
                        {
                            "weekly"
                        }
                        _ => "full",
                    },
                }
            };
            Some((id, count, expires, kind))
        })
        .collect();
    let next = live
        .iter()
        .find(|(id, _, _, _)| block["next_grant_id"] == *id);
    let Some((id, _, expires, _)) = next else {
        return Some(json!({"availableCount":0}));
    };
    let mut result = json!({"availableCount":live.iter().fold(0u64,|sum,g|sum.saturating_add(g.1)), "nextCreditId":id});
    if let Some(expires) = expires {
        result["nextExpiresAt"] = json!(expires);
    }
    let kinds = [
        ("session","5-hour reset","Refills your 5-hour limit."),
        ("weekly","Weekly reset","Refills your weekly limit."),
        ("fable","Fable reset","Refills your Fable allowance and gives back what Fable used on your weekly limit. It doesn't reset your whole week."),
        ("full","Full reset","Refills your 5-hour and weekly limits."),
    ];
    let options: Vec<_> = kinds.iter().filter_map(|(kind,label,description)| {
        let mut grants = live.iter().filter(|g| g.3 == *kind && g.1 > 0);
        let first = grants.next()?;
        let count = grants.fold(first.1,|sum,g|sum.saturating_add(g.1));
        let mut option = json!({"creditId":first.0,"label":label,"description":description,"availableCount":count});
        if let Some(expires) = &first.2 { option["expiresAt"] = json!(expires); }
        Some(option)
    }).collect();
    result["options"] = json!(options);
    Some(result)
}

async fn read_account(instance: &Instance) -> Option<String> {
    let source = if instance.has_custom_home() {
        instance.config_dir()
    } else {
        super::process::home()
    };
    let bytes = tokio::fs::read(source.join(".claude.json")).await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    string(&value["oauthAccount"], "organizationUuid").map(str::to_owned)
}

async fn token(instance: &Instance) -> Option<String> {
    if cfg!(target_os = "macos") || !instance.usage_access {
        return None;
    }
    let bytes = tokio::fs::read(instance.config_dir().join(".credentials.json"))
        .await
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    string(&value["claudeAiOauth"], "accessToken").map(str::to_owned)
}

fn client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

fn headers(
    request: reqwest::RequestBuilder,
    token: &str,
    version: &str,
) -> reqwest::RequestBuilder {
    request
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(
            "user-agent",
            format!("claude-cli/{version} (external, cli)"),
        )
}

pub(super) async fn inspect(instance: &Instance, version: &str) -> Option<Value> {
    let token = token(instance).await?;
    let response: Value = headers(
        client()?.get(format!("{API}/api/oauth/usage")),
        &token,
        version,
    )
    .query(&[("cedar_ember", "1"), ("skip_spend", "1")])
    .timeout(Duration::from_secs(10))
    .send()
    .await
    .ok()?
    .error_for_status()
    .ok()?
    .json()
    .await
    .ok()?;
    credits(&response["cedar_ember"], now_ms())
}

pub(super) async fn account_id(instance: &Instance) -> Option<String> {
    if !instance.usage_access {
        return None;
    }
    read_account(instance).await
}

async fn consume(
    state: &Arc<AppState>,
    instance: &Instance,
    requested: Option<&str>,
) -> Result<&'static str, &'static str> {
    if !instance.usage_access {
        return Ok("noCredit");
    }
    let group = instance.group();
    let lock = state
        .claude
        .claims
        .accounts
        .lock()
        .unwrap()
        .entry(group.clone())
        .or_default()
        .clone();
    let mut outstanding = lock.lock().await;
    let snapshot = status::current(state, instance);
    let credit = &snapshot["usageLimits"]["resetCredits"];
    let grant = if let Some(requested) = requested {
        credit["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|option| {
                (option["creditId"] == requested)
                    .then(|| string(option, "creditId"))
                    .flatten()
            })
    } else {
        string(credit, "nextCreditId")
    };
    let Some(grant) = grant.filter(|grant| valid_grant(grant)) else {
        return Ok("noCredit");
    };
    let Some(version) = string(&snapshot, "version") else {
        return Ok("noCredit");
    };
    let token = token(instance)
        .await
        .ok_or("Sign in to Claude again to redeem resets.")?;
    let org = read_account(instance)
        .await
        .ok_or("Claude could not read its account.")?;
    let mut url = reqwest::Url::parse(API).map_err(|_| "Claude could not redeem the reset.")?;
    url.path_segments_mut()
        .map_err(|_| "Claude could not redeem the reset.")?
        .extend(["api", "organizations", &org, "reset_rate_limits"]);
    let key = format!("{org}:{grant}");
    let id = outstanding
        .entry(key.clone())
        .or_insert_with(|| uuid::Uuid::new_v4().to_string());
    let response = headers(
        client()
            .ok_or("Claude could not redeem the reset.")?
            .post(url),
        &token,
        version,
    )
    .json(&json!({"program":"cedar_ember","grant_id":grant,"request_id":id}))
    .timeout(Duration::from_secs(25))
    .send()
    .await
    .map_err(|_| "Claude could not redeem the reset.")?;
    let error = match response.status().as_u16() {
        429 => Some("Claude is rate limiting resets. Try again soon."),
        401 | 403 => Some("Sign in to Claude again to redeem resets."),
        _ => None,
    };
    if let Some(error) = error {
        outstanding.remove(&key);
        return Err(error);
    }
    let body: Value = response
        .error_for_status()
        .map_err(|_| "Claude could not redeem the reset.")?
        .json()
        .await
        .map_err(|_| "Claude could not confirm the reset.")?;
    let outcome = match body["result"].as_str() {
        Some("reset") => Ok("reset"),
        Some("not_limited") => Ok("nothingToReset"),
        Some("already_used") => Ok("alreadyRedeemed"),
        Some("ineligible") => Ok("noCredit"),
        Some("cooldown") => Err("Claude resets are cooling down. Try again later."),
        _ => return Err(
            "Claude could not confirm the reset. If you are still limited in a moment, try again.",
        ),
    };
    outstanding.remove(&key);
    for other in Instance::all(&state.settings.current())
        .into_iter()
        .filter(|i| i.group() == group)
    {
        status::refresh(state, &json!({"instanceId":other.id})).await;
    }
    outcome
}

pub(crate) fn rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    request: ReqId,
    input: Value,
) {
    let (state, tx) = (state.clone(), tx.clone());
    tokio::spawn(async move {
        let id = string(&input, "instanceId").unwrap_or("unknown");
        let result = if let Some(instance) =
            Instance::from_settings(&state.settings.current(), id).filter(|i| i.enabled)
        {
            consume(&state, &instance, string(&input, "creditId")).await
        } else {
            Err("Reset credits are unavailable for this provider.")
        };
        let _ = tx.send(match result {
            Ok(outcome) => success(&request,json!({"outcome":outcome})),
            Err(detail) => failure(&request,json!({"_tag":"ProviderSetupError","instanceId":id,"operation":"consume-reset-credit","detail":detail})),
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offers_only_live_grants_and_groups_matching_allowances() {
        let block = json!({"eligible":true,"next_grant_id":"weekly-1","grants":[
            {"id":"weekly-1","type":"weekly","resets_left":2,"usable_now":true},
            {"id":"weekly-2","type":"weekly","resets_left":1,"usable_now":true},
            {"id":"session","type":"session","resets_left":1,"usable_now":true,"ends_at":"2020-01-01T00:00:00Z"},
            {"id":"paused","type":"full","resets_left":4,"usable_now":true,"paused":true}
        ]});
        let credits = credits(&block, now_ms()).unwrap();
        assert_eq!(credits["availableCount"], 3);
        assert_eq!(credits["options"].as_array().unwrap().len(), 1);
        assert_eq!(credits["options"][0]["creditId"], "weekly-1");
    }
}
