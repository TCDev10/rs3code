use super::process::{home, string, Instance, Wire, DRIVER};
use crate::rpc::{chunk, success, Out, ReqId};
use crate::state::AppState;
use crate::threads::now;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub(super) struct Snapshot {
    instance: Instance,
    fields: Value,
    routes: HashMap<String, String>,
    overage: Option<String>,
}

pub(super) fn merge_config(claude: &super::Claude, config: &mut Value) {
    let instances = Instance::all(&config["settings"]);
    let Some(providers) = config["providers"].as_array_mut() else {
        return;
    };
    let Some(template) = providers.iter().find(|p| p["driver"] == DRIVER).cloned() else {
        return;
    };
    providers
        .retain(|p| p["driver"] != DRIVER || instances.iter().any(|i| p["instanceId"] == i.id));
    let snapshots = claude.snapshots.lock().unwrap();
    for instance in instances {
        let existing = providers
            .iter()
            .position(|p| p["instanceId"] == instance.id);
        let mut provider = existing
            .map(|index| providers[index].clone())
            .unwrap_or_else(|| {
                let mut provider = template.clone();
                for key in [
                    "usageLimits",
                    "message",
                    "version",
                    "slashCommands",
                    "skills",
                ] {
                    provider.as_object_mut().unwrap().remove(key);
                }
                provider["installed"] = json!(false);
                provider["status"] = json!("warning");
                provider["auth"] = json!({"status":"unknown"});
                provider
            });
        provider["instanceId"] = json!(instance.id);
        provider["displayName"] = json!(instance.label);
        if let Some(accent) = &instance.accent {
            provider["accentColor"] = json!(accent);
        }
        provider["continuation"] = json!({"groupKey":instance.group()});
        provider["enabled"] = json!(instance.enabled);
        provider["reportsContextWindow"] = json!(true);
        provider["setup"]["canInstall"] = json!(instance.binary() == Path::new("claude"));
        if let Some(snapshot) = snapshots
            .get(&instance.id)
            .filter(|s| s.instance == instance)
        {
            let object = provider.as_object_mut().unwrap();
            object.remove("message");
            for (key, value) in snapshot.fields.as_object().into_iter().flatten() {
                object.insert(key.clone(), value.clone());
            }
        } else if !instance.enabled {
            provider["installed"] = json!(false);
            provider["version"] = Value::Null;
            provider["status"] = json!("warning");
            provider["auth"] = json!({"status":"unknown"});
            provider["message"] = json!("Claude is disabled in T3 Code settings.");
        }
        if let Some(models) = provider["models"].as_array_mut() {
            if let Some(custom) = instance.config["customModels"].as_array() {
                for model in custom {
                    if let Some(slug) = string(model, "slug") {
                        if !models.iter().any(|m| m["slug"] == slug) {
                            models.push(
                                json!({"slug":slug,"name":string(model,"name").unwrap_or(slug),
                                "isCustom":true,"capabilities":{"optionDescriptors":[
                                    {"id":"ultracode","label":"Ultracode","type":"boolean"}
                                ]}}),
                            );
                        }
                    }
                }
            }
        }
        if let Some(index) = existing {
            providers[index] = provider;
        } else {
            providers.push(provider);
        }
    }
}

pub(super) fn model_route(state: &AppState, instance: &Instance, model: &str) -> String {
    state
        .claude
        .snapshots
        .lock()
        .unwrap()
        .get(&instance.id)
        .filter(|s| &s.instance == instance)
        .and_then(|s| s.routes.get(model))
        .cloned()
        .unwrap_or_else(|| model.to_owned())
}

pub(super) fn current(state: &AppState, instance: &Instance) -> Value {
    state
        .claude
        .snapshots
        .lock()
        .unwrap()
        .get(&instance.id)
        .filter(|s| &s.instance == instance)
        .map(|s| s.fields.clone())
        .unwrap_or_default()
}

fn slash_commands(commands: Option<&Vec<Value>>) -> Vec<Value> {
    let mut items = vec![json!({
        "name":"compact",
        "description":"Summarize the conversation and reduce context usage"
    })];
    let mut seen = HashSet::from(["compact".to_owned()]);
    for command in commands.into_iter().flatten() {
        let Some(name) = string(command, "name").map(|name| name.trim_start_matches('/')) else {
            continue;
        };
        if !seen.insert(name.to_owned()) {
            continue;
        }
        let mut item = json!({"name": name});
        if let Some(description) = string(command, "description") {
            item["description"] = json!(description);
        }
        if let Some(hint) = string(command, "argumentHint") {
            item["input"] = json!({"hint":hint});
        }
        items.push(item);
    }
    items
}

fn ultracode(options: Vec<Value>) -> Vec<Value> {
    let Some(index) = options.iter().position(|option| {
        option["id"] == "effort"
            && option["type"] == "select"
            && option["options"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|level| level["id"] == "ultracode")
    }) else {
        return options;
    };
    let mut options = options;
    let effort = &mut options[index];
    let has_xhigh = effort["options"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|level| level["id"] == "xhigh");
    if let Some(levels) = effort["options"].as_array_mut() {
        levels.retain(|level| level["id"] != "ultracode");
        if !has_xhigh {
            levels.push(json!({"id":"xhigh","label":"xhigh"}));
        }
    }
    options.insert(
        index + 1,
        json!({"id":"ultracode","label":"Ultracode","type":"boolean"}),
    );
    options
}

fn catalog(models: &Value) -> (Vec<Value>, HashMap<String, String>) {
    let mut routes = HashMap::new();
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for model in models.as_array().into_iter().flatten() {
        let Some(value) = string(model, "value").filter(|s| !s.eq_ignore_ascii_case("default"))
        else {
            continue;
        };
        let slug = string(model, "resolvedModel").unwrap_or(value);
        if !seen.insert(slug) {
            continue;
        }
        routes.insert(slug.to_owned(), value.to_owned());
        let effort: Vec<_> = model["supportedEffortLevels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|level| !level.is_empty())
            .map(|level| json!({"id":level,"label":level}))
            .collect();
        let mut options = Vec::new();
        if model["supportsThinkingOff"] == true {
            options.push(json!({"id":"thinking","label":"Thinking","type":"boolean"}));
        }
        if !effort.is_empty() {
            options
                .push(json!({"id":"effort","label":"Reasoning","type":"select","options":effort}));
        }
        if model["supportsFastMode"] == true {
            options.push(json!({"id":"fastMode","label":"Fast Mode","type":"boolean"}));
        }
        let mut entry = json!({"slug":slug,"name":string(model,"displayName").unwrap_or(slug),
            "isCustom":false,"capabilities":{"optionDescriptors":ultracode(options)}});
        if slug != value {
            entry["aliases"] = json!([value]);
        }
        entries.push(entry);
    }
    (entries, routes)
}

fn auth_info(status: Option<&Value>, account: &Value) -> Value {
    let api_key = string(account, "apiKeySource").is_some_and(|s| s != "none")
        || status
            .and_then(|s| string(s, "authMethod"))
            .is_some_and(|s| {
                matches!(
                    s.to_ascii_lowercase().replace(['_', '-'], "").as_str(),
                    "apikey" | "anthropicapikey" | "anthropicauthtoken"
                )
            });
    let subscription = string(account, "subscriptionType")
        .or_else(|| status.and_then(|s| string(s, "subscriptionType")))
        .filter(|s| *s != "none");
    let email = string(account, "email").or_else(|| status.and_then(|s| string(s, "email")));
    let provider =
        string(account, "apiProvider").or_else(|| status.and_then(|s| string(s, "apiProvider")));
    let authenticated = api_key
        || provider.is_some_and(|s| !matches!(s, "firstParty" | "none"))
        || status.is_some_and(|s| s["loggedIn"] == true)
        || string(account, "tokenSource").is_some_and(|s| s != "none")
        || subscription.is_some();
    let mut auth = json!({"status":if authenticated {"authenticated"}
        else if status.is_some() || !account.is_null() {"unauthenticated"} else {"unknown"}});
    if authenticated {
        if api_key {
            auth["type"] = json!("apiKey");
            auth["label"] = json!("Claude API Key");
        } else if provider == Some("bedrock") {
            auth["type"] = json!("bedrock");
            auth["label"] = json!("Amazon Bedrock");
        } else if let Some(plan) = subscription {
            let normalized = plan.to_ascii_lowercase().replace(['_', '-', ' '], "");
            let normalized = normalized.strip_prefix("claude").unwrap_or(&normalized);
            let normalized = normalized
                .strip_suffix("subscription")
                .unwrap_or(normalized);
            let label = match normalized {
                "max" | "max5" | "max5x" | "maxplan" => "Max",
                "max20" | "max20x" => "Ultra",
                "enterprise" => "Enterprise",
                "team" => "Team",
                "pro" => "Pro",
                "free" => "Free",
                _ => plan,
            };
            auth["type"] = json!(plan);
            auth["label"] = json!(format!("Claude {label} Subscription"));
        }
        if let Some(email) = email {
            auth["email"] = json!(email);
        }
        auth["canLogout"] = json!(!api_key && provider.is_none_or(|p| p == "firstParty"));
    }
    auth
}

fn window(id: &str, scoped: Option<&str>, percent: f64, reset: Option<String>) -> Option<Value> {
    let (id, kind, label, duration) = match id {
        "five_hour" => (id.to_owned(), "session", "Session".into(), 300),
        "seven_day" => (id.to_owned(), "weekly", "Weekly".into(), 10080),
        "seven_day_overage_included" => {
            let name = scoped?;
            let key = name
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("_");
            (
                format!("seven_day_{key}"),
                "weekly",
                format!("Weekly · {name}"),
                10080,
            )
        }
        _ => return None,
    };
    let mut entry = json!({"id":id,"kind":kind,"label":label,"windowDurationMins":duration,
        "usedPercent":percent.clamp(0.0,100.0)});
    if let Some(reset) = reset {
        entry["resetsAt"] = json!(reset);
    }
    Some(entry)
}

fn usage(usage: Option<&Value>) -> (Value, Option<String>) {
    let checked = now();
    let Some(usage) = usage else {
        return (
            json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":"probeFailed"}}),
            None,
        );
    };
    let rates = &usage["rate_limits"];
    if usage["rate_limits_available"] != true || !rates.is_object() {
        let reason = if usage["rate_limits_available"] == false {
            "unsupported"
        } else {
            "probeFailed"
        };
        return (
            json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":reason}}),
            None,
        );
    }
    let mut windows = Vec::new();
    let mut overage = None;
    let rate_window = |id, name, rate: &Value| {
        let reset = string(rate, "resets_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|date| crate::auth::iso(date.timestamp_millis()));
        window(id, name, rate["utilization"].as_f64()?, reset)
    };
    for id in ["five_hour", "seven_day"] {
        windows.extend(rate_window(id, None, &rates[id]));
    }
    for rate in rates["model_scoped"].as_array().into_iter().flatten() {
        if let Some(name) = string(rate, "display_name") {
            if let Some(entry) = rate_window("seven_day_overage_included", Some(name), rate) {
                windows.push(entry);
                overage.get_or_insert_with(|| name.to_owned());
            }
        }
    }
    let spend = &rates["spend"];
    let minor = (&spend["used"], &spend["limit"]);
    let spend_percent = if spend["enabled"] == true
        && minor.0["currency"].is_string()
        && minor.0["currency"] == minor.1["currency"]
        && minor.0["exponent"] == minor.1["exponent"]
    {
        minor.0["amount_minor"]
            .as_f64()
            .zip(minor.1["amount_minor"].as_f64())
            .filter(|(used, limit)| *used >= 0.0 && *limit > 0.0)
            .map(|(used, limit)| used / limit * 100.0)
    } else {
        None
    };
    let extra = &rates["extra_usage"];
    let spend_percent = spend_percent.or_else(|| {
        if extra["is_enabled"] != true {
            return None;
        }
        let amounts = extra["used_credits"]
            .as_f64()
            .zip(extra["monthly_limit"].as_f64())
            .filter(|(used, limit)| *used >= 0.0 && *limit > 0.0)
            .map(|(used, limit)| used / limit * 100.0);
        amounts.or_else(|| {
            extra["utilization"]
                .as_f64()
                .filter(|percent| *percent >= 0.0)
        })
    });
    if let Some(percent) = spend_percent {
        windows.push(json!({"id":"monthly_spend","kind":"monthly","label":"Monthly spend","usedPercent":percent.clamp(0.0,100.0)}));
    }
    let mut limits = json!({"checkedAt":checked,"windows":windows});
    if extra["is_enabled"] == true && extra["monthly_limit"] == 0 {
        limits["zeroSpendCap"] = json!(true);
    }
    (limits, overage)
}

pub(super) fn rate_event(state: &AppState, instance: &Instance, info: &Value) {
    let Some(id) = string(info, "rateLimitType") else {
        return;
    };
    let Some(utilization) = info["utilization"].as_f64() else {
        return;
    };
    let mut snapshots = state.claude.snapshots.lock().unwrap();
    let snapshot = snapshots
        .entry(instance.id.clone())
        .or_insert_with(|| Snapshot {
            instance: instance.clone(),
            fields: json!({}),
            routes: HashMap::new(),
            overage: None,
        });
    if &snapshot.instance != instance {
        return;
    }
    let reset = info["resetsAt"]
        .as_i64()
        .filter(|s| *s > 0)
        .and_then(|s| s.checked_mul(1000))
        .filter(|ms| chrono::DateTime::from_timestamp_millis(*ms).is_some())
        .map(crate::auth::iso);
    let Some(mut entry) = window(id, snapshot.overage.as_deref(), utilization * 100.0, reset)
    else {
        return;
    };
    let limits = &mut snapshot.fields["usageLimits"];
    if limits["unavailable"]["reason"] == "unsupported" {
        return;
    }
    if !limits.is_object() {
        *limits = json!({"checkedAt":now(),"windows":[]});
    }
    let Some(windows) = limits["windows"].as_array_mut() else {
        return;
    };
    if let Some(existing) = windows.iter_mut().find(|w| w["id"] == entry["id"]) {
        if entry["resetsAt"].is_null() && !existing["resetsAt"].is_null() {
            entry["resetsAt"] = existing["resetsAt"].clone();
        }
        if *existing == entry {
            return;
        }
        *existing = entry;
    } else {
        windows.push(entry);
    }
    limits["checkedAt"] = json!(now());
    let _ = state.claude.provider_changes.send(());
}

async fn inspect(instance: Instance, cwd: Option<&str>) -> Snapshot {
    let mut snapshot = Snapshot {
        instance,
        fields: json!({"checkedAt":now(),"installed":false,"status":"warning",
            "auth":{"status":"unknown"},"version":null}),
        routes: HashMap::new(),
        overage: None,
    };
    let instance = &snapshot.instance;
    if !instance.enabled {
        snapshot.fields["status"] = json!("disabled");
        snapshot.fields["message"] = json!("Claude is disabled in T3 Code settings.");
        return snapshot;
    }
    snapshot.fields["skills"] = json!(super::skills::discover(
        instance,
        cwd.map(Path::new).filter(|path| path.is_dir()),
    ));
    snapshot.fields["slashCommands"] = json!(slash_commands(None));
    let version = instance.output(&["--version"]).await;
    let Ok((true, version)) = version else {
        snapshot.fields["status"] = json!("error");
        snapshot.fields["message"] = json!("Claude Code could not be found or could not start.");
        return snapshot;
    };
    snapshot.fields["installed"] = json!(true);
    if let Some(version) = String::from_utf8_lossy(&version)
        .split_whitespace()
        .find(|v| {
            v.chars().next().is_some_and(|c| c.is_ascii_digit())
                && v.contains('.')
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        })
    {
        snapshot.fields["version"] = json!(version);
    }
    let (auth, (init, reported_usage)) =
        tokio::join!(instance.auth_status(), capabilities(instance, cwd));
    let auth = auth_info(auth.as_ref(), &init["account"]);
    snapshot.fields["status"] = json!(if auth["status"] == "authenticated" {
        "ready"
    } else {
        "warning"
    });
    if auth["status"] == "unauthenticated" {
        snapshot.fields["message"] = json!("Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again.");
    }
    snapshot.fields["auth"] = auth;
    snapshot.fields["skills"] = json!(super::skills::discover(
        instance,
        cwd.map(Path::new).filter(|path| path.is_dir()),
    ));
    let (models, routes) = catalog(&init["models"]);
    if !models.is_empty() {
        snapshot.fields["models"] = json!(models);
        snapshot.routes = routes;
    }
    snapshot.fields["slashCommands"] = json!(slash_commands(init["commands"].as_array()));
    let (mut limits, overage) = usage(reported_usage.as_ref());
    let account = &init["account"];
    let saved_oauth = string(account, "subscriptionType").is_some()
        && !string(account, "apiKeySource").is_some_and(|source| source != "none")
        && !instance.explicit_oauth();
    if saved_oauth && instance.usage_access {
        if let Some(id) = super::credits::account_id(instance).await {
            snapshot.fields["auth"]["workspaceId"] = json!(id);
        }
        if limits["unavailable"].is_null() {
            if let Some(version) = string(&snapshot.fields, "version") {
                if let Some(credits) = super::credits::inspect(instance, version).await {
                    limits["resetCredits"] = credits;
                }
            }
        }
    }
    snapshot.fields["usageLimits"] = limits;
    snapshot.overage = overage;
    snapshot
}

async fn capabilities(instance: &Instance, cwd: Option<&str>) -> (Value, Option<Value>) {
    let host = home();
    let cwd = cwd.map(Path::new).filter(|p| p.is_dir()).unwrap_or(&host);
    let mut command = instance.command(cwd);
    command
        .args([
            "--no-session-persistence",
            "--strict-mcp-config",
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ])
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .env("CLAUDE_CODE_AUTO_CONNECT_IDE", "0")
        .env("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1");
    let Ok(mut wire) = Wire::spawn(&mut command) else {
        return (Value::Null, None);
    };
    let init = tokio::time::timeout(Duration::from_secs(25), async {
        wire.initialize().await.ok()?;
        wire.response("initialize").await
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    if init.is_null() {
        return (init, None);
    }
    let usage = tokio::time::timeout(Duration::from_secs(12), async {
        wire.request("usage", json!({"subtype":"get_usage","skipBehaviors":true}))
            .await
            .ok()?;
        wire.response("usage").await
    })
    .await
    .ok()
    .flatten();
    (init, usage)
}

pub(super) async fn refresh(state: &Arc<AppState>, payload: &Value) -> Option<Snapshot> {
    let requested = string(payload, "instanceId");
    let scoped = requested.zip(string(payload, "cwd"));
    let instances = Instance::all(&state.settings.current());
    let checks = instances
        .into_iter()
        .filter(|instance| requested.is_none_or(|id| id == instance.id))
        .map(|instance| inspect(instance, scoped.map(|(_, cwd)| cwd)));
    let mut checked = futures_util::future::join_all(checks).await;
    if scoped.is_some() {
        return checked.pop();
    }
    let settings = state.settings.current();
    let mut snapshots = state.claude.snapshots.lock().unwrap();
    for snapshot in checked {
        let instance = &snapshot.instance;
        if Instance::from_settings(&settings, &instance.id).as_ref() == Some(instance) {
            snapshots.insert(instance.id.clone(), snapshot);
        }
    }
    let _ = state.claude.provider_changes.send(());
    None
}

pub(crate) async fn refresh_live(
    state: &Arc<AppState>,
    payload: &Value,
) -> Option<(String, Value)> {
    let workspace = if payload["limitsOnly"] == true {
        let limits = json!({"instanceId": payload["instanceId"]});
        refresh(state, &limits).await
    } else {
        refresh(state, payload).await
    };
    workspace.map(|snapshot| (snapshot.instance.id, snapshot.fields))
}

pub(crate) fn refresh_rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    id: ReqId,
    payload: Value,
) {
    let (state, tx) = (state.clone(), tx.clone());
    tokio::spawn(async move {
        let workspace = if payload["limitsOnly"] == true {
            let limits = json!({"instanceId":payload["instanceId"]});
            refresh(&state, &limits).await
        } else {
            refresh(&state, &payload).await
        };
        let mut providers = state.server_config()["providers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(workspace) = workspace {
            if let Some(provider) = providers
                .iter_mut()
                .find(|p| p["instanceId"] == workspace.instance.id)
            {
                let obj = provider.as_object_mut().unwrap();
                for (key, value) in workspace.fields.as_object().into_iter().flatten() {
                    obj.insert(key.clone(), value.clone());
                }
            }
        }
        if let Some(instance) = string(&payload, "instanceId") {
            providers.retain(|p| p["instanceId"] == instance);
        }
        if payload["modelCatalogOnly"] == true
            || payload["limitsOnly"] == true
            || (payload["omitProviders"] == true && string(&payload, "cwd").is_none())
        {
            providers.clear();
        }
        let _ = tx.send(success(&id, json!({"providers":providers})));
    });
}

pub(crate) fn config_stream(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    id: ReqId,
) -> tokio::task::JoinHandle<()> {
    let mut settings = state.settings.changes.subscribe();
    let mut providers = state.claude.provider_changes.subscribe();
    let _ = tx.send(chunk(
        &id,
        vec![json!({"version":1,"type":"snapshot","config":state.server_config()})],
    ));
    super::Claude::ensure_probed(state);
    let (state, tx) = (state.clone(), tx.clone());
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                change = settings.recv() => {
                    if matches!(change, Err(tokio::sync::broadcast::error::RecvError::Closed)) { break; }
                    json!({"version":1,"type":"settingsUpdated","payload":{"settings":state.settings.current()}})
                }
                change = providers.recv() => {
                    if matches!(change, Err(tokio::sync::broadcast::error::RecvError::Closed)) { break; }
                    json!({"version":1,"type":"providerStatuses","payload":{"providers":state.server_config()["providers"]}})
                }
            };
            if tx.send(chunk(&id, vec![event])).is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_subscription_and_api_key_auth_from_cli_status() {
        let cli = json!({"loggedIn":true,"subscriptionType":"claudeMax20xSubscription","apiProvider":"firstParty"});
        assert_eq!(
            auth_info(Some(&cli), &Value::Null)["label"],
            "Claude Ultra Subscription"
        );
        assert_eq!(
            auth_info(
                Some(&json!({"loggedIn":false})),
                &json!({"apiKeySource":"ANTHROPIC_API_KEY"})
            )["canLogout"],
            false
        );
        assert_eq!(
            auth_info(Some(&json!({"loggedIn":false})), &Value::Null)["status"],
            "unauthenticated"
        );
    }

    #[test]
    fn discovers_concrete_model_ids_with_cli_aliases() {
        let (models, routes) = catalog(&json!([
            {"value":"default","resolvedModel":"claude-example"},
            {"value":"sonnet","resolvedModel":"claude-example","displayName":"Example",
             "supportedEffortLevels":["low","high"],"supportsFastMode":true},
            {"value":"claude-example","displayName":"Duplicate"}
        ]));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "claude-example");
        assert_eq!(routes["claude-example"], "sonnet");
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][0]["options"][1]["id"],
            "high"
        );
        let (ultracode, _) = catalog(&json!([
            {"value":"opus","resolvedModel":"claude-opus","supportedEffortLevels":["high","ultracode"]}
        ]));
        let descriptors = ultracode[0]["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap();
        assert_eq!(descriptors[0]["options"].as_array().unwrap().len(), 2);
        assert_eq!(descriptors[1]["id"], "ultracode");
        assert_eq!(slash_commands(None)[0]["name"], "compact");
    }

    #[test]
    fn distinguishes_usage_probe_percentages_from_stream_fractions() {
        let (limits, overage) = usage(Some(&json!({"rate_limits_available":true,"rate_limits":{
            "five_hour":{"utilization":41.2,"resets_at":"2026-03-26T14:00:00Z"},
            "model_scoped":[{"display_name":"Example Model","utilization":30}]
        }})));
        assert_eq!(limits["windows"][0]["usedPercent"], 41.2);
        let id = limits["windows"][1]["id"].as_str().unwrap();
        let updated = window(
            "seven_day_overage_included",
            overage.as_deref(),
            0.55 * 100.0,
            None,
        )
        .unwrap();
        assert_eq!(updated["id"], id);
        assert!((updated["usedPercent"].as_f64().unwrap() - 55.0).abs() < 0.00001);
        assert_eq!(
            usage(Some(&json!({"rate_limits_available":false}))).0["unavailable"]["reason"],
            "unsupported"
        );
    }
}
