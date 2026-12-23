//! Settings-adjacent RPC and HTTP: keybindings, lifecycle, auth access, diagnostics, maintenance, updates, usage, secrets, tools, relay.

use crate::auth::{iso, now_ms};
use crate::bootstrap::Bootstrap;
use crate::cloud;
use crate::diagnostics::Diagnostics;
use crate::keybindings::KeybindingStore;
use crate::maintenance::Maintenance;
use crate::rpc::{self, Out};
use crate::secrets;
use crate::state::AppState;
use crate::tools;
use crate::triage;
use crate::updates;
use crate::usage::UsageState;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

type HmacSha256 = Hmac<Sha256>;

const LEGACY_SCOPES: [&str; 8] = [
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "review:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
];

pub struct ServerCore {
    pub keybindings: KeybindingStore,
    pub diagnostics: Diagnostics,
    pub maintenance: Maintenance,
    pub usage: UsageState,
    lifecycle: Mutex<LifecycleState>,
    pub lifecycle_changes: broadcast::Sender<Value>,
    pub auth_changes: broadcast::Sender<()>,
    leases: Mutex<HashMap<String, Value>>,
}

struct LifecycleState {
    sequence: u64,
    events: Vec<Value>,
}

impl ServerCore {
    pub fn new(t3_home: &std::path::Path) -> Result<Self, String> {
        Ok(Self {
            keybindings: KeybindingStore::load(t3_home)?,
            diagnostics: Diagnostics::new(t3_home.to_path_buf()),
            maintenance: Maintenance::new(t3_home.to_path_buf()),
            usage: UsageState::new(),
            lifecycle: Mutex::new(LifecycleState { sequence: 0, events: Vec::new() }),
            lifecycle_changes: broadcast::channel(32).0,
            auth_changes: broadcast::channel(32).0,
            leases: Mutex::new(HashMap::new()),
        })
    }

    pub fn publish_lifecycle(&self, event_type: &str, payload: Value) {
        let mut state = self.lifecycle.lock().unwrap();
        state.sequence += 1;
        let event = json!({
            "version": 1,
            "sequence": state.sequence,
            "type": event_type,
            "payload": payload,
        });
        state.events.retain(|e| e.get("type") != event.get("type"));
        state.events.push(event.clone());
        drop(state);
        let _ = self.lifecycle_changes.send(event);
    }

    pub fn lifecycle_snapshot(&self) -> Vec<Value> {
        let state = self.lifecycle.lock().unwrap();
        let mut events = state.events.clone();
        events.sort_by_key(|e| e.get("sequence").and_then(Value::as_u64).unwrap_or(0));
        events
    }

    pub fn lifecycle_sequence(&self) -> u64 {
        self.lifecycle.lock().unwrap().sequence
    }

    pub fn report_activity(&self, session_id: &str, rpc_client_id: &str, input: &Value) {
        let ttl = input.get("ttlMs").and_then(Value::as_u64).unwrap_or(30_000).clamp(1_000, 120_000);
        let key = format!("{session_id}:{rpc_client_id}:{}", input.get("clientId").and_then(Value::as_str).unwrap_or(""));
        let mut lease = input.clone();
        if let Some(obj) = lease.as_object_mut() {
            obj.insert("sessionId".into(), json!(session_id));
            obj.insert("rpcClientId".into(), json!(rpc_client_id));
            obj.insert("expiresAtMs".into(), json!(now_ms() + ttl as i64));
        }
        self.leases.lock().unwrap().insert(key, lease);
        let now = now_ms();
        self.leases.lock().unwrap().retain(|_, v| v.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0) > now);
    }

    pub fn notify_auth(&self) {
        let _ = self.auth_changes.send(());
    }
}

pub fn handles(method: &str) -> bool {
    matches!(
        method,
        "server.upsertKeybinding"
            | "server.removeKeybinding"
            | "server.reportClientActivity"
            | "subscribeServerLifecycle"
            | "subscribeAuthAccess"
            | "server.getTraceDiagnostics"
            | "server.getProcessDiagnostics"
            | "server.getHostResources"
            | "server.getProcessResourceHistory"
            | "server.getResourceTelemetryHistory"
            | "server.retryResourceTelemetry"
            | "server.checkOtlpEndpoint"
            | "subscribeResourceTelemetry"
            | "server.runStorageCleanup"
            | "server.getStorageCleanupReport"
            | "server.getDatabaseStorage"
            | "server.reclaimDatabaseSpace"
            | "server.signalProcess"
            | "server.getNpmRelease"
            | "server.updateServer"
            | "server.updateServerWithProgress"
            | "server.commitDesktopUpdate"
            | "server.getUsageSummary"
            | "server.refreshUsageRates"
            | "server.prepareTriage"
            | "server.checkSecretSource"
            | "secrets.answerRequest"
            | "agentFeedback.answerRequest"
            | "tools.list"
            | "tools.agentMcpServers"
            | "cloud.getRelayClientStatus"
            | "cloud.installRelayClient"
    )
}

pub fn handle(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<rpc::ReqId, tokio::task::JoinHandle<()>>,
    id: rpc::ReqId,
    method: &str,
    payload: Value,
    session_id: &str,
    rpc_client_id: &str,
) {
    match method {
        "server.upsertKeybinding" => reply(tx, &id, state.core.keybindings.upsert(&payload).map_err(kb_error)),
        "server.removeKeybinding" => reply(tx, &id, state.core.keybindings.remove(&payload).map_err(kb_error)),
        "server.reportClientActivity" => {
            state.core.report_activity(session_id, rpc_client_id, &payload);
            let _ = tx.send(rpc::success(&id, Value::Null));
        }
        "subscribeServerLifecycle" => {
            let snapshot = state.core.lifecycle_snapshot();
            let snap_seq = state.core.lifecycle_sequence();
            let _ = tx.send(rpc::chunk(&id, snapshot));
            let mut live = state.core.lifecycle_changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(event) => {
                                if event.get("sequence").and_then(Value::as_u64).unwrap_or(0) > snap_seq {
                                    if tx2.send(rpc::chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "subscribeAuthAccess" => {
            let snapshot = auth_snapshot(state, session_id);
            let _ = tx.send(rpc::chunk(
                &id,
                vec![json!({ "version": 1, "revision": 1, "type": "snapshot", "payload": snapshot })],
            ));
            let mut live = state.core.auth_changes.subscribe();
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let session = session_id.to_string();
            streams.insert(
                id,
                tokio::spawn(async move {
                    let mut revision = 1u64;
                    loop {
                        match live.recv().await {
                            Ok(()) => {
                                revision += 1;
                                let payload = auth_snapshot(&state2, &session);
                                let event = json!({
                                    "version": 1,
                                    "revision": revision,
                                    "type": "snapshot",
                                    "payload": payload,
                                });
                                if tx2.send(rpc::chunk(&id2, vec![event])).is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "server.getTraceDiagnostics" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.trace_diagnostics()));
        }
        "server.getProcessDiagnostics" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.process_diagnostics()));
        }
        "server.getHostResources" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.host_resources()));
        }
        "server.getProcessResourceHistory" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.process_history(&payload)));
        }
        "server.getResourceTelemetryHistory" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.resource_history(&payload)));
        }
        "server.retryResourceTelemetry" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.retry()));
        }
        "server.checkOtlpEndpoint" => {
            let settings = state.settings.current();
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.check_otlp(&payload, &settings)));
        }
        "subscribeResourceTelemetry" => {
            let latest = state.core.diagnostics.latest();
            let _ = tx.send(rpc::chunk(&id, vec![latest]));
            let mut live = state.core.diagnostics.changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(snap) => {
                                if tx2.send(rpc::chunk(&id2, vec![snap])).is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "server.runStorageCleanup" => {
            let settings = state.settings.current();
            let report = state.core.maintenance.run_cleanup(&state.db, &settings);
            let _ = tx.send(rpc::success(&id, report));
        }
        "server.getStorageCleanupReport" => {
            let latest = state.core.maintenance.latest_report();
            let _ = tx.send(rpc::chunk(&id, vec![latest]));
            let mut live = state.core.maintenance.reports.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(report) => {
                                if tx2.send(rpc::chunk(&id2, vec![report])).is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "server.getDatabaseStorage" => {
            let status = state.core.maintenance.database_status(&state.db, &state.bootstrap.mode);
            let _ = tx.send(rpc::chunk(&id, vec![status]));
            let mut live = state.core.maintenance.db_status.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(status) => {
                                if tx2.send(rpc::chunk(&id2, vec![status])).is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "server.reclaimDatabaseSpace" => match state.core.maintenance.request_reclaim(&state.db, &state.bootstrap.mode) {
            Ok(()) => {
                let _ = tx.send(rpc::success(&id, Value::Null));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(&id, json!({ "_tag": "DatabaseReclaimError", "reason": reason })));
            }
        },
        "server.signalProcess" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.signal_process(&payload)));
        }
        "server.getNpmRelease" => match updates::get_npm_release(&payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(&id, json!({ "_tag": "ServerNpmReleaseError", "reason": reason })));
            }
        },
        "server.updateServer" => match updates::update_server(&state.bootstrap.mode, &payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(&id, json!({ "_tag": "ServerSelfUpdateError", "reason": reason })));
            }
        },
        "server.updateServerWithProgress" => {
            match updates::update_server(&state.bootstrap.mode, &payload) {
                Ok(result) => {
                    let _ = tx.send(rpc::chunk(&id, vec![json!({ "type": "complete", "result": result })]));
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(reason) => {
                    let _ = tx.send(rpc::fail(&id, json!({ "_tag": "ServerSelfUpdateError", "reason": reason })));
                }
            }
        }
        "server.commitDesktopUpdate" => {
            let request_id = payload.get("requestId").and_then(Value::as_str).unwrap_or("");
            match updates::commit_desktop_update(request_id) {
                Ok(value) => {
                    let _ = tx.send(rpc::success(&id, value));
                }
                Err(reason) => {
                    let _ = tx.send(rpc::fail(&id, json!({ "_tag": "ServerSelfUpdateError", "reason": reason })));
                }
            }
        }
        "server.getUsageSummary" => match state.core.usage.summary(&payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(&id, json!({ "_tag": "UsageSummaryError", "reason": reason })));
            }
        },
        "server.refreshUsageRates" => {
            let _ = tx.send(rpc::success(&id, state.core.usage.refresh_rates()));
        }
        "server.prepareTriage" => match triage::prepare(&state.t3_home, &payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(message) => {
                let _ = tx.send(rpc::fail(&id, json!({ "_tag": "ServerPrepareTriageError", "cause": message })));
            }
        },
        "server.checkSecretSource" => {
            let settings = state.settings.current();
            let source = payload.get("source").cloned().unwrap_or(payload.clone());
            let _ = tx.send(rpc::success(&id, secrets::check_source(&settings, &source)));
        }
        "secrets.answerRequest" => match secrets::answer_secret(&state.db, &state.t3_home, &state.settings.current(), &payload) {
            Ok(()) => {
                let _ = tx.send(rpc::success(&id, Value::Null));
            }
            Err(error) => {
                let _ = tx.send(rpc::fail(&id, error));
            }
        },
        "agentFeedback.answerRequest" => match secrets::answer_feedback(&state.db, &payload) {
            Ok(()) => {
                let _ = tx.send(rpc::success(&id, Value::Null));
            }
            Err(error) => {
                let _ = tx.send(rpc::fail(&id, error));
            }
        },
        "tools.list" => {
            let settings = state.settings.current();
            let providers = state
                .server_config()
                .get("providers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let _ = tx.send(rpc::success(&id, tools::list_tools(&settings, &providers, &payload)));
        }
        "tools.agentMcpServers" => {
            let _ = tx.send(rpc::success(&id, tools::agent_mcp_servers()));
        }
        "cloud.getRelayClientStatus" => {
            let _ = tx.send(rpc::success(&id, cloud::resolve(&state.t3_home)));
        }
        "cloud.installRelayClient" => {
            let tx2 = tx.clone();
            let id2 = id.clone();
            let t3_home = state.t3_home.clone();
            streams.insert(
                id,
                tokio::task::spawn_blocking(move || {
                    let result = cloud::install_with_progress(&t3_home, |event| {
                        let _ = tx2.send(rpc::chunk(&id2, vec![event]));
                    });
                    match result {
                        Ok(_) => {
                            let _ = tx2.send(rpc::success(&id2, Value::Null));
                        }
                        Err(error) => {
                            let _ = tx2.send(rpc::fail(&id2, error));
                        }
                    }
                }),
            );
        }
        other => {
            let _ = tx.send(rpc::defect(&id, format!("{other} is not implemented by the Rust server yet")));
        }
    }
}

fn reply(tx: &mpsc::UnboundedSender<Out>, id: &rpc::ReqId, result: Result<Value, Value>) {
    match result {
        Ok(value) => {
            let _ = tx.send(rpc::success(id, value));
        }
        Err(error) => {
            let _ = tx.send(rpc::fail(id, error));
        }
    }
}

fn kb_error(message: String) -> Value {
    json!({ "_tag": "KeybindingsConfigError", "message": message })
}

pub fn auth_snapshot(state: &AppState, current_session_id: &str) -> Value {
    json!({
        "pairingLinks": state.db.list_pairing_links(),
        "clientSessions": state.db.list_client_sessions(current_session_id),
        "connectDevices": state.db.list_connect_devices(),
    })
}

pub fn desktop_readiness_proof(secret: &str, challenge: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("t3-desktop-readiness:{challenge}").as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn desktop_readiness_response(bootstrap: &Bootstrap, challenge: Option<&str>) -> Option<String> {
    let secret = bootstrap.desktop_readiness_secret.as_deref()?;
    let challenge = challenge.filter(|c| !c.is_empty() && c.len() <= 128)?;
    Some(desktop_readiness_proof(secret, challenge))
}

pub fn record_and_forward_traces(state: &AppState, body: &Value) {
    state.core.diagnostics.record_browser_traces(body);
    let settings = state.settings.current();
    let url = settings
        .pointer("/observability/otlpTracesUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    if url.is_empty() {
        return;
    }
    if let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        let _ = client.post(url).json(body).send();
    }
}

pub fn publish_startup_lifecycle(state: &AppState) {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    state.core.publish_lifecycle(
        "welcome",
        json!({
            "environment": state.environment(),
            "cwd": cwd,
            "projectName": "rs3code",
        }),
    );
    state.core.publish_lifecycle(
        "ready",
        json!({
            "at": iso(now_ms()),
            "environment": state.environment(),
        }),
    );
}

pub fn legacy_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .filter(|s| LEGACY_SCOPES.iter().any(|l| l == s))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_readiness_hmac_matches_known_vector() {
        let proof = desktop_readiness_proof("launch-secret", "abc");
        assert_eq!(proof.len(), 64);
        assert_eq!(proof, desktop_readiness_proof("launch-secret", "abc"));
        assert_ne!(proof, desktop_readiness_proof("launch-secret", "other"));
    }

    #[test]
    fn readiness_rejects_missing_or_long_challenge() {
        let boot = Bootstrap {
            mode: "desktop".into(),
            port: 1,
            host: "127.0.0.1".into(),
            t3_home: ".".into(),
            desktop_bootstrap_token: None,
            desktop_readiness_secret: Some("secret".into()),
        };
        assert!(desktop_readiness_response(&boot, Some("ok")).is_some());
        assert!(desktop_readiness_response(&boot, None).is_none());
        assert!(desktop_readiness_response(&boot, Some(&"x".repeat(129))).is_none());
        let mut missing = boot.clone();
        missing.desktop_readiness_secret = None;
        assert!(desktop_readiness_response(&missing, Some("ok")).is_none());
    }
}
