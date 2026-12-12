use crate::codex_app_server::{is_codex, wire::Wire};
use crate::codex_store::field;
use crate::state::AppState;
use crate::threads::now;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub(super) struct Catalog {
    entries: Mutex<HashMap<String, Entry>>,
    pub changes: broadcast::Sender<()>,
}

#[derive(Default)]
struct Entry {
    models: Option<Vec<Value>>,
    limits: Option<Value>,
    snapshot: Option<Value>,
    model_check: Option<Instant>,
    limits_check: Option<Instant>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            changes: broadcast::channel(32).0,
        }
    }
}

impl Catalog {
    fn check_due(&self, instance: &str, models: bool, bypass: bool) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.entry(instance.to_owned()).or_default();
        let last = if models {
            &mut entry.model_check
        } else {
            &mut entry.limits_check
        };
        let ttl = if models {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(60)
        };
        if !bypass && last.is_some_and(|last| last.elapsed() < ttl) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    pub fn update_limits(&self, instance: &str, snapshot: &Value) {
        let Some(fields) = snapshot
            .as_object()
            .filter(|_| !snapshot["limitId"].as_str().is_some_and(|id| id != "codex"))
        else {
            return;
        };
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.entry(instance.into()).or_default();
        let merged = entry.snapshot.get_or_insert_with(|| json!({}));
        for key in [
            "limitId",
            "planType",
            "rateLimitReachedType",
            "primary",
            "secondary",
            "individualLimit",
            "resetCredits",
        ] {
            if let Some(value) = fields.get(key) {
                merged[key] = value.clone();
            }
        }
        let Some(limits) = usage_limits(merged) else {
            return;
        };
        let changed = !entry.limits.as_ref().is_some_and(|v| {
            v["windows"] == limits["windows"] && v.get("resetCredits") == limits.get("resetCredits")
        });
        entry.limits = Some(limits);
        if changed {
            let _ = self.changes.send(());
        }
    }

    pub fn reset_at(&self, instance: &str) -> Option<String> {
        let entries = self.entries.lock().unwrap();
        let limits = entries.get(instance)?.limits.as_ref()?;
        limits["windows"]
            .as_array()?
            .iter()
            .filter(|v| v["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
            .map(|w| w["resetsAt"].as_str())
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .max()
            .map(str::to_owned)
    }

    fn set_models(&self, instance: &str, models: Vec<Value>) {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.entry(instance.into()).or_default();
        if entry.models.as_ref() != Some(&models) {
            entry.models = Some(models);
            let _ = self.changes.send(());
        }
    }
}

pub(super) fn usage_allowed(state: &AppState, instance: &str) -> bool {
    state.settings.current()["providerInstances"][instance]["usageAccess"] == "allowed"
}

pub(super) fn apply(state: &AppState, config: &mut Value) {
    let entries = state.codex.catalog.entries.lock().unwrap();
    let Some(providers) = config["providers"].as_array_mut() else {
        return;
    };
    for provider in providers {
        if provider["driver"] != "codex" {
            continue;
        }
        let instance = field(provider, "instanceId").to_owned();
        if let Some(entry) = entries.get(&instance) {
            if let Some(models) = &entry.models {
                let base = provider["models"].as_array();
                provider["models"] = json!(models
                    .iter()
                    .map(|model| {
                        let mut live = model.clone();
                        if let Some(known) = base
                            .into_iter()
                            .flatten()
                            .find(|m| m["slug"] == model["slug"])
                        {
                            for key in ["badge", "shortName", "aliases"] {
                                if let Some(value) = known.get(key) {
                                    live[key] = value.clone();
                                }
                            }
                        }
                        live
                    })
                    .chain(
                        base.into_iter()
                            .flatten()
                            .filter(|model| model["isCustom"] == true)
                            .cloned()
                    )
                    .collect::<Vec<_>>());
            }
            if usage_allowed(state, &instance) {
                if let Some(limits) = &entry.limits {
                    provider["usageLimits"] = limits.clone();
                }
            } else if let Some(object) = provider.as_object_mut() {
                object.remove("usageLimits");
            }
        }
    }
}

pub(super) async fn refresh(state: &AppState, input: &Value) -> Value {
    let config = state.settings.current();
    let mut instances = vec!["codex".to_owned()];
    if let Some(additional) = config["providerInstances"].as_object() {
        instances.extend(
            additional
                .keys()
                .filter(|id| id.as_str() != "codex")
                .cloned(),
        );
    }
    for instance in instances {
        if !is_codex(state, &instance)
            || input["instanceId"]
                .as_str()
                .is_some_and(|id| id != instance)
        {
            continue;
        }
        let fresh = input["fresh"] == true;
        let refresh_models = input["refreshModels"] == true;
        let models = (refresh_models || input["limitsOnly"] != true)
            && state
                .codex
                .catalog
                .check_due(&instance, true, fresh || refresh_models);
        let limits = usage_allowed(state, &instance)
            && input["modelCatalogOnly"] != true
            && state.codex.catalog.check_due(&instance, false, fresh);
        if models || limits {
            let cwd = input["cwd"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            if let Ok(mut wire) = Wire::spawn(state, &instance, &cwd) {
                if wire.initialize().await.is_ok() {
                    if models {
                        if let Ok(catalog) = read_models(&mut wire).await {
                            state.codex.catalog.set_models(&instance, catalog);
                        }
                    }
                    if limits {
                        if let Ok(limits) = wire.call("account/rateLimits/read", Value::Null).await
                        {
                            let mut snapshot = limits["rateLimitsByLimitId"]
                                .get("codex")
                                .unwrap_or(&limits["rateLimits"])
                                .clone();
                            if let Some(credits) =
                                limits.get("resetCredits").filter(|v| v.is_object())
                            {
                                if let Some(snapshot) = snapshot.as_object_mut() {
                                    snapshot.insert("resetCredits".into(), credits.clone());
                                }
                            }
                            state.codex.catalog.update_limits(&instance, &snapshot);
                        }
                    }
                    wire.stop().await;
                }
            }
        }
    }
    let providers = if input["omitProviders"] == true
        || input["limitsOnly"] == true
        || input["modelCatalogOnly"] == true
    {
        json!([])
    } else {
        state.server_config()["providers"].clone()
    };
    json!({"providers":providers})
}

async fn read_models(wire: &mut Wire) -> Result<Vec<Value>, String> {
    let mut result = Vec::new();
    let mut params = json!({});
    let mut cursors = HashSet::new();
    let mut seen = HashSet::new();
    loop {
        let response = wire.call("model/list", params).await?;
        let models = response["data"]
            .as_array()
            .ok_or("Invalid Codex model list")?;
        for model in models {
            let slug = model["model"]
                .as_str()
                .or_else(|| model["id"].as_str())
                .unwrap_or("");
            if slug.is_empty() || model["hidden"] == true || !seen.insert(slug.to_owned()) {
                continue;
            }
            let name = model["displayName"]
                .as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or(slug);
            result.push(json!({"slug":slug,"name":name,"isCustom":false,"isDefault":model["isDefault"]==true,
                "capabilities":model_capabilities(model)}));
        }
        let Some(cursor) = response["nextCursor"].as_str().filter(|v| !v.is_empty()) else {
            return Ok(result);
        };
        if cursors.len() >= 64 || !cursors.insert(cursor.to_owned()) {
            return Err("Invalid Codex model pagination".into());
        }
        params = json!({"cursor":cursor});
    }
}

fn model_capabilities(model: &Value) -> Value {
    let mut descriptors = Vec::new();
    let default_effort = field(model, "defaultReasoningEffort");
    let effort: Vec<_> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let id = v["reasoningEffort"].as_str().filter(|v| !v.is_empty())?;
            let label = match id {
                "xhigh" => "Extra High",
                "none" => "None",
                "minimal" => "Minimal",
                "low" => "Low",
                "medium" => "Medium",
                "high" => "High",
                "max" => "Max",
                _ => id,
            };
            Some(json!({"id":id,"label":label,"isDefault":id==default_effort}))
        })
        .collect();
    if !effort.is_empty() {
        let mut descriptor =
            json!({"id":"reasoningEffort","label":"Reasoning","type":"select","options":effort});
        if !default_effort.is_empty() {
            descriptor["currentValue"] = json!(default_effort);
        }
        descriptors.push(descriptor);
    }
    let service_tiers = model["serviceTiers"]
        .as_array()
        .filter(|v| !v.is_empty())
        .map(|tiers| {
            tiers
                .iter()
                .filter_map(|tier| {
                    let id = tier["id"].as_str().filter(|v| !v.is_empty())?;
                    let label = tier["name"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .unwrap_or(id);
                    Some((id, label, field(tier, "description")))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            model["additionalSpeedTiers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|tier| {
                    let id = tier.as_str().filter(|v| !v.is_empty())?;
                    Some((id, if id == "fast" { "Fast" } else { id }, ""))
                })
                .collect()
        });
    if !service_tiers.is_empty() {
        let default_tier = field(model, "defaultServiceTier");
        let default_tier = if service_tiers.iter().any(|(id, _, _)| *id == default_tier) {
            default_tier
        } else {
            "default"
        };
        let mut options =
            vec![json!({"id":"default","label":"Standard","isDefault":default_tier=="default"})];
        for (id, label, description) in service_tiers {
            if id != "default" {
                let mut option = json!({"id":id,"label":label,"isDefault":id==default_tier});
                if !description.is_empty() {
                    option["description"] = json!(description);
                }
                options.push(option);
            }
        }
        descriptors.push(json!({"id":"serviceTier","label":"Service Tier","type":"select","options":options,"currentValue":default_tier}));
    }
    json!({"optionDescriptors":descriptors})
}

fn usage_limits(snapshot: &Value) -> Option<Value> {
    if !snapshot.is_object() || snapshot["limitId"].as_str().is_some_and(|id| id != "codex") {
        return None;
    }
    let monthly = matches!(field(snapshot, "planType"), "free" | "go");
    let mut windows = Vec::new();
    for (id, fallback) in [
        ("primary", if monthly { 43200 } else { 300 }),
        ("secondary", 10080),
    ] {
        let window = &snapshot[id];
        let Some(percent) = window["usedPercent"].as_f64() else {
            continue;
        };
        let minutes = window["windowDurationMins"].as_u64().unwrap_or(fallback);
        let (kind, label) = if minutes >= 43200 {
            ("monthly", "Monthly")
        } else if minutes >= 10080 {
            ("weekly", "Weekly")
        } else {
            ("session", "Session")
        };
        let mut item = json!({"id":id,"kind":kind,"label":label,"windowDurationMins":minutes,"usedPercent":percent.clamp(0.0,100.0)});
        if let Some(reset) = epoch(&window["resetsAt"]) {
            item["resetsAt"] = json!(reset);
        }
        windows.push(item);
    }
    let individual = &snapshot["individualLimit"];
    if let Some(remaining) = individual["remainingPercent"].as_f64() {
        let mut item = json!({"id":"individual","kind":"monthly","label":"Monthly credit limit","usedPercent":(100.0-remaining).clamp(0.0,100.0)});
        if let Some(reset) = epoch(&individual["resetsAt"]) {
            item["resetsAt"] = json!(reset);
        }
        windows.push(item);
    }
    let mut result = json!({"checkedAt":now(),"windows":windows});
    let credits = &snapshot["resetCredits"];
    if let Some(count) = credits["availableCount"].as_u64() {
        result["resetCredits"] = json!({"availableCount":count});
        let earliest = credits["credits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["status"] == "available")
            .filter_map(|v| v["expiresAt"].as_i64())
            .filter(|v| *v > 0)
            .min();
        if let Some(expiry) = earliest.and_then(|v| epoch(&json!(v))) {
            result["resetCredits"]["nextExpiresAt"] = json!(expiry);
        }
    }
    Some(result)
}

fn epoch(value: &Value) -> Option<String> {
    let seconds = value.as_i64().filter(|v| *v > 0)?;
    chrono::DateTime::from_timestamp(seconds, 0)?;
    Some(crate::auth::iso(seconds.checked_mul(1000)?))
}

pub(super) async fn config_change(
    state: &AppState,
    settings: &mut broadcast::Receiver<Value>,
    catalog: &mut broadcast::Receiver<()>,
) -> Option<Value> {
    tokio::select! {
        result=settings.recv()=>match result {
            Ok(settings)=>Some(json!({"version":1,"type":"settingsUpdated","payload":{"settings":settings}})),
            Err(broadcast::error::RecvError::Lagged(_))=>Some(json!({"version":1,"type":"snapshot","config":state.server_config()})),
            Err(broadcast::error::RecvError::Closed)=>None,
        },
        result=catalog.recv()=>match result {
            Ok(())|Err(broadcast::error::RecvError::Lagged(_))=>Some(json!({"version":1,"type":"providerStatuses",
                "payload":{"providers":state.server_config()["providers"]}})),
            Err(broadcast::error::RecvError::Closed)=>None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn catalog_paginates_without_losing_native_defaults() {
        let (mut wire, peer) = Wire::pair();
        let scripted = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            for (cursor, next, model) in [
                (
                    Value::Null,
                    json!("more"),
                    json!({"model":"fixture","displayName":"Fixture","isDefault":true,
                    "supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"}],"defaultReasoningEffort":"high",
                    "serviceTiers":[{"id":"fast","name":"Fast"}],"defaultServiceTier":"fast"}),
                ),
                (
                    json!("more"),
                    Value::Null,
                    json!({"model":"second","displayName":"Second"}),
                ),
            ] {
                let frame: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(frame["method"], "model/list");
                assert_eq!(frame["params"]["cursor"], cursor);
                let result = json!({"id":frame["id"],"result":{"data":[model],"nextCursor":next}});
                write
                    .write_all(format!("{result}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let models = read_models(&mut wire).await.unwrap();
        scripted.await.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][0]["currentValue"],
            "high"
        );
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][1]["currentValue"],
            "fast"
        );
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(models[1]["slug"], "second");
    }

    #[test]
    fn sparse_limits_retain_other_account_windows() {
        let catalog = Catalog::default();
        let mut changes = catalog.changes.subscribe();
        catalog.update_limits(
            "codex",
            &json!({"limitId":"codex","primary":{"usedPercent":100,"resetsAt":1800000000},
            "secondary":{"usedPercent":95,"resetsAt":1800000600}}),
        );
        changes.try_recv().unwrap();
        assert_eq!(catalog.reset_at("codex"), epoch(&json!(1800000000)));
        catalog.update_limits(
            "codex",
            &json!({"limitId":"codex","secondary":{"usedPercent":100,"resetsAt":1800000600}}),
        );
        changes.try_recv().unwrap();
        assert_eq!(catalog.reset_at("codex"), epoch(&json!(1800000600)));
        catalog.update_limits(
            "codex",
            &json!({"limitId":"separate-model","primary":null,"secondary":null}),
        );
        assert!(changes.try_recv().is_err());
        assert_eq!(catalog.reset_at("codex"), epoch(&json!(1800000600)));
    }
}
