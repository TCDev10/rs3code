//! Other providers and provider management for the Rust server.

pub(crate) mod acp;
mod acp_live;
mod antigravity_install;
mod cursor;
mod installation;
mod maintenance;
mod manage;
mod muse;
mod opencode;
mod probe;
pub(crate) mod process;
mod projection;
mod turn;
pub(crate) use cursor::rewind_cursor;
pub(crate) use installation::manifest as bundled_manifest;
pub(crate) use opencode::rewind_opencode;
pub(crate) use probe::cursor_api_key;
pub(crate) use turn::rewind_pi;
pub(crate) mod update;

#[cfg(test)]
mod tests;

use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

type ProcessEnv = BTreeMap<String, String>;

fn now_iso() -> String {
    crate::auth::iso(crate::auth::now_ms())
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default()
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

pub const OTHER_DRIVERS: &[&str] = &[
    "cursor",
    "fx",
    "opencode",
    "antigravity",
    "kiro",
    "pi",
    "muse",
    "acpRegistry",
];

#[derive(Clone)]
pub struct InstanceConfig {
    pub instance_id: String,
    pub driver: String,
    pub display_name: String,
    pub enabled: bool,
    pub config: Value,
}

impl InstanceConfig {
    pub fn string(&self, key: &str) -> Option<String> {
        self.config
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|v| !v.is_empty())
    }

    pub fn binary(&self, default: &str) -> String {
        self.string("binaryPath")
            .unwrap_or_else(|| default.to_string())
    }
}

pub struct ProviderHub {
    snapshots: Mutex<HashMap<String, Value>>,
    pub changes: tokio::sync::broadcast::Sender<Value>,
    pub manage: manage::ManageState,
    pub(crate) updates: update::Updates,
}

impl ProviderHub {
    pub fn new() -> Self {
        Self {
            snapshots: Mutex::new(HashMap::new()),
            changes: tokio::sync::broadcast::channel(64).0,
            manage: manage::ManageState::new(),
            updates: update::Updates::default(),
        }
    }

    pub(crate) fn apply_live_state(&self, instance_id: &str, row: &mut Value) {
        *row = self.updates.apply(instance_id, std::mem::take(row));
        let auth = self.manage.url_auth.lock().unwrap();
        if let Some((_, request)) = auth
            .iter()
            .filter(|((id, _), _)| id == instance_id)
            .min_by_key(|(_, request)| request.action["createdAt"].as_str())
        {
            row["auth"]["action"] = request.action.clone();
        }
    }

    pub fn try_snapshots(&self) -> Result<HashMap<String, Value>, ()> {
        self.snapshots.try_lock().map(|g| g.clone()).map_err(|_| ())
    }

    pub async fn refresh_all(&self, state: &AppState) {
        for (instance_id, driver) in listed_instances(state) {
            self.probe(state, &instance_id, &driver).await;
        }
        let _ = self.changes.send(Value::Null);
    }

    pub async fn refresh_instance(&self, state: &AppState, instance_id: &str) {
        let driver = turn::driver_for_instance(state, instance_id);
        self.probe(state, instance_id, &driver).await;
        let _ = self.changes.send(Value::Null);
    }

    async fn probe(&self, state: &AppState, instance_id: &str, driver: &str) {
        if OTHER_DRIVERS.contains(&driver) {
            let snap = probe::probe_instance(state, instance_id, driver).await;
            self.snapshots
                .lock()
                .await
                .insert(instance_id.to_owned(), snap);
        }
        let cfg = instance_config(state, instance_id, driver);
        if cfg.enabled
            && matches!(
                driver,
                "codex" | "claudeAgent" | "opencode" | "pi" | "fx" | "muse" | "antigravity"
            )
        {
            if let Some(row) = state.server_config()["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["instanceId"] == instance_id)
                .cloned()
            {
                let caps = installation::capabilities(state, &cfg).await;
                let update_checks = state.settings.current()["enableProviderUpdateChecks"] != false;
                let row =
                    installation::with_version_advisory(row, caps.as_ref(), update_checks).await;
                self.updates.record_advisory(instance_id, &row);
            }
        }
    }

    pub async fn overlay_providers(&self, state: &AppState) -> Vec<Value> {
        let mut cfg = state.server_config_base();
        let snapshots = self.snapshots.lock().await;
        if let Some(providers) = cfg.get_mut("providers").and_then(Value::as_array_mut) {
            for provider in providers.iter_mut() {
                let Some(id) = provider.get("instanceId").and_then(Value::as_str) else {
                    continue;
                };
                let id = id.to_owned();
                if let Some(live) = snapshots.get(&id) {
                    merge_snapshot(provider, live);
                }
                self.apply_live_state(&id, provider);
            }
        }
        cfg.get("providers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn providers_snapshot(&self, state: &AppState) -> Vec<Value> {
        if self.snapshots.lock().await.is_empty() {
            self.refresh_all(state).await;
        }
        self.overlay_providers(state).await
    }

    pub async fn server_config(&self, state: &AppState) -> Value {
        if self.snapshots.lock().await.is_empty() {
            self.refresh_all(state).await;
        }
        let mut cfg = state.server_config_base();
        cfg["providers"] = json!(self.overlay_providers(state).await);
        cfg
    }
}

pub(crate) fn merge_snapshot(target: &mut Value, live: &Value) {
    let Some(obj) = target.as_object_mut() else {
        return;
    };
    for key in [
        "enabled",
        "installed",
        "version",
        "status",
        "auth",
        "checkedAt",
        "message",
        "models",
        "slashCommands",
        "skills",
        "displayName",
        "installedVersion",
        "usageLimits",
        "versionAdvisory",
    ] {
        if let Some(v) = live.get(key) {
            obj.insert(key.to_string(), v.clone());
        } else if key == "usageLimits" || key == "installedVersion" {
            obj.remove(key);
        }
    }
}

pub fn listed_instances(state: &AppState) -> Vec<(String, String)> {
    let cfg = state.server_config_base();
    let mut out = Vec::new();
    if let Some(providers) = cfg.get("providers").and_then(Value::as_array) {
        for provider in providers {
            let id = provider
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let driver = provider.get("driver").and_then(Value::as_str).unwrap_or(id);
            if !id.is_empty() {
                out.push((id.to_string(), driver.to_string()));
            }
        }
    }
    let settings = state.settings.current();
    if let Some(map) = settings.get("providerInstances").and_then(Value::as_object) {
        for (id, cfg) in map {
            if out.iter().any(|(existing, _)| existing == id) {
                continue;
            }
            let driver = cfg.get("driver").and_then(Value::as_str).unwrap_or(id);
            out.push((id.clone(), driver.to_string()));
        }
    }
    out
}

pub fn instance_config(state: &AppState, instance_id: &str, driver: &str) -> InstanceConfig {
    let settings = state.settings.current();
    let stored = settings["providerInstances"][instance_id].clone();
    let template = state.server_config_base();
    let template_provider = template
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|p| p.get("instanceId").and_then(Value::as_str) == Some(instance_id));
    let enabled = stored
        .get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| stored.pointer("/config/enabled").and_then(Value::as_bool))
        .or_else(|| {
            template_provider
                .and_then(|p| p.get("enabled"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    let display_name = stored
        .get("displayName")
        .and_then(Value::as_str)
        .or_else(|| {
            template_provider
                .and_then(|p| p.get("displayName"))
                .and_then(Value::as_str)
        })
        .unwrap_or(driver)
        .to_string();
    let config = stored
        .get("config")
        .cloned()
        .unwrap_or_else(|| stored.clone());
    InstanceConfig {
        instance_id: instance_id.to_string(),
        driver: stored
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or(driver)
            .to_string(),
        display_name,
        enabled,
        config,
    }
}

pub fn handles_rpc(method: &str) -> bool {
    matches!(
        method,
        "server.getConfig"
            | "server.refreshProviders"
            | "server.getProviderRuntimeModeLimits"
            | "server.listTextGeneratorModels"
            | "server.searchAcpRegistry"
            | "server.prepareAcpRegistryAgent"
            | "server.uninstallAcpRegistryManagedBinary"
            | "server.acceptAcpRegistryUrlAuth"
            | "server.listAcpRegistrySessions"
            | "server.importAcpRegistrySession"
            | "server.deleteAcpRegistrySession"
            | "server.listAcpRegistryProviders"
            | "server.setAcpRegistryProvider"
            | "server.disableAcpRegistryProvider"
            | "server.logoutAcpRegistry"
            | "agentSessions.scan"
            | "agentSessions.import"
            | "provider.consumeResetCredit"
            | "provider.uploadFeedback"
            | "provider.mcpSignIn.start"
            | "provider.mcpSignIn.complete"
            | "provider.auth.start"
            | "provider.auth.respond"
            | "provider.auth.complete"
            | "provider.auth.cancel"
            | "provider.auth.removeMethod"
            | "provider.auth.logout"
            | "provider.auth.subscribe"
            | "provider.install.start"
            | "provider.install.cancel"
            | "provider.install.subscribe"
            | "provider.install.remove"
            | "provider.chatgpt.reconnect-profile"
            | "provider.chatgpt.import-profile"
            | "provider.chatgpt.handoff.subscribe"
            | "subscribeServerConfig"
    )
}

pub async fn dispatch(
    state: &Arc<AppState>,
    owner: &str,
    method: &str,
    payload: Value,
) -> Result<RpcOut, String> {
    let hub = &state.providers;
    match method {
        "server.getConfig" => Ok(RpcOut::Value(hub.server_config(state).await)),
        "subscribeServerConfig" => Ok(RpcOut::Value(json!({
            "version": 1,
            "type": "snapshot",
            "config": hub.server_config(state).await
        }))),
        "server.refreshProviders" => {
            if payload.get("modelCatalogOnly").and_then(Value::as_bool) == Some(true)
                || payload.get("limitsOnly").and_then(Value::as_bool) == Some(true)
            {
                if let Some(id) = payload.get("instanceId").and_then(Value::as_str) {
                    hub.refresh_instance(state, id).await;
                } else {
                    hub.refresh_all(state).await;
                }
                return Ok(RpcOut::Value(json!({ "providers": [] })));
            }
            if let Some(id) = payload.get("instanceId").and_then(Value::as_str) {
                hub.refresh_instance(state, id).await;
            } else {
                hub.refresh_all(state).await;
            }
            if payload.get("omitProviders").and_then(Value::as_bool) == Some(true) {
                return Ok(RpcOut::Value(json!({ "providers": [] })));
            }
            Ok(RpcOut::Value(
                json!({ "providers": hub.overlay_providers(state).await }),
            ))
        }
        "server.getProviderRuntimeModeLimits" => {
            Ok(RpcOut::Value(manage::runtime_mode_limits(state, &payload)))
        }
        "server.listTextGeneratorModels" => Ok(RpcOut::Value(
            manage::list_text_generator_models(state, &payload).await?,
        )),
        "server.searchAcpRegistry" => Ok(RpcOut::Value(
            manage::search_acp_registry(hub, &payload).await?,
        )),
        "server.prepareAcpRegistryAgent" => Ok(RpcOut::Value(
            manage::prepare_acp_agent(hub, state, &payload).await?,
        )),
        "server.uninstallAcpRegistryManagedBinary" => Ok(RpcOut::Value(
            manage::uninstall_acp_binary(state, &payload).await?,
        )),
        "server.acceptAcpRegistryUrlAuth" => Ok(RpcOut::Value(
            manage::accept_acp_url_auth(hub, &payload).await?,
        )),
        "server.listAcpRegistrySessions" => Ok(RpcOut::Value(
            manage::list_acp_sessions_rpc(state, &payload).await?,
        )),
        "server.importAcpRegistrySession" => Ok(RpcOut::Value(
            manage::import_acp_session(state, &payload).await?,
        )),
        "server.deleteAcpRegistrySession" => Ok(RpcOut::Value(
            manage::delete_acp_session(state, &payload).await?,
        )),
        "server.listAcpRegistryProviders" => Ok(RpcOut::Value(
            manage::list_acp_providers(state, &payload).await?,
        )),
        "server.setAcpRegistryProvider" => Ok(RpcOut::Value(
            manage::set_acp_provider(state, &payload).await?,
        )),
        "server.disableAcpRegistryProvider" => Ok(RpcOut::Value(
            manage::disable_acp_provider(state, &payload).await?,
        )),
        "server.logoutAcpRegistry" => Ok(RpcOut::Value(
            manage::logout_acp_registry(hub, state, &payload).await?,
        )),
        "agentSessions.scan" => Ok(RpcOut::Value(manage::scan_agent_sessions(state))),
        "agentSessions.import" => Ok(RpcOut::Value(manage::import_agent_sessions(
            state, &payload,
        )?)),
        "provider.consumeResetCredit" => Ok(RpcOut::Value(
            manage::consume_reset_credit(state, &payload).await?,
        )),
        "provider.uploadFeedback" => Ok(RpcOut::Value(manage::upload_feedback(state, &payload)?)),
        "provider.mcpSignIn.start" => {
            Ok(RpcOut::Value(manage::mcp_sign_in_start(state, &payload)?))
        }
        "provider.mcpSignIn.complete" => Ok(RpcOut::Value(manage::mcp_sign_in_complete(
            state, &payload,
        )?)),
        "provider.auth.start" => Ok(RpcOut::Value(
            manage::auth_start(hub, state, owner, &payload).await?,
        )),
        "provider.auth.respond" => Ok(RpcOut::Value(
            manage::auth_respond(hub, owner, &payload).await?,
        )),
        "provider.auth.complete" => Ok(RpcOut::Value(
            manage::auth_complete(hub, state, owner, &payload).await?,
        )),
        "provider.auth.cancel" => Ok(RpcOut::Value(
            manage::auth_cancel(hub, owner, &payload).await?,
        )),
        "provider.auth.removeMethod" => {
            Ok(RpcOut::Value(manage::auth_remove_method(&payload).await?))
        }
        "provider.auth.logout" => Ok(RpcOut::Value(
            manage::auth_logout(hub, state, &payload).await?,
        )),
        "provider.auth.subscribe" => Ok(RpcOut::Stream(
            manage::auth_subscribe_snapshot(hub, &payload).await,
        )),
        "provider.install.start" => Ok(RpcOut::Value(
            manage::install_start(hub, state, &payload).await?,
        )),
        "provider.install.cancel" => {
            Ok(RpcOut::Value(manage::install_cancel(hub, &payload).await?))
        }
        "provider.install.subscribe" => Ok(RpcOut::Stream(
            manage::install_subscribe_snapshot(hub, state, &payload).await,
        )),
        "provider.install.remove" => Ok(RpcOut::Value(
            manage::install_remove(hub, state, &payload).await?,
        )),
        "provider.chatgpt.reconnect-profile" => {
            Ok(RpcOut::Value(manage::chatgpt_reconnect(state, &payload)?))
        }
        "provider.chatgpt.import-profile" => {
            Ok(RpcOut::Value(manage::chatgpt_import(state, &payload)?))
        }
        "provider.chatgpt.handoff.subscribe" => Ok(RpcOut::Stream(
            manage::chatgpt_handoff_snapshot(hub, &payload).await,
        )),
        _ => Err(format!("{method} is not a provider RPC")),
    }
}

#[derive(Debug)]
pub enum RpcOut {
    Value(Value),
    Stream(Value),
}

pub(crate) async fn run_provider_turn(
    state: &Arc<AppState>,
    thread_id: &str,
    turn: &crate::threads::ProviderTurn,
    controls: &mut tokio::sync::mpsc::Receiver<crate::codex_session::Control>,
) -> Result<String, String> {
    turn::run_turn(state, thread_id, turn, controls).await
}

fn provider_mcp_servers(projection: &projection::Projection<'_>, init: &Value) -> Vec<Value> {
    if init.pointer("/agentCapabilities/mcpCapabilities/http") != Some(&Value::Bool(true)) {
        return Vec::new();
    }
    crate::mcp_gateway::provider_servers(
        projection.state,
        projection.thread,
        &format!("session:rs3:{}", projection.turn.run),
    )
}

pub fn runtime_mode_limits(state: &AppState, payload: &Value) -> Value {
    manage::runtime_mode_limits(state, payload)
}

pub fn thread_uses_other_provider(state: &AppState, thread_id: &str) -> bool {
    let Some(thread) = state.db.thread_payload(thread_id) else {
        return false;
    };
    let instance = thread
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let driver = turn::driver_for_instance(state, instance);
    turn::handles_driver(&driver)
}
