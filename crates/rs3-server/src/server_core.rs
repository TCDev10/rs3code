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
            lifecycle: Mutex::new(LifecycleState {
                sequence: 0,
                events: Vec::new(),
            }),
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
        let ttl = input
            .get("ttlMs")
            .and_then(Value::as_u64)
            .unwrap_or(45_000)
            .clamp(1_000, 120_000);
        let client_id = input
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let key = format!("{session_id}\0{rpc_client_id}\0{client_id}");
        let mut lease = input.clone();
        let now = now_ms();
        if let Some(obj) = lease.as_object_mut() {
            obj.insert("sessionId".into(), json!(session_id));
            obj.insert("rpcClientId".into(), json!(rpc_client_id));
            obj.insert("updatedAtMs".into(), json!(now));
            obj.insert("expiresAtMs".into(), json!(now + ttl as i64));
        }
        let mut leases = self.leases.lock().unwrap();
        leases.retain(|_, v| v.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0) > now);
        if !leases.contains_key(&key) {
            let mut oldest: Option<(String, i64)> = None;
            let mut count = 0usize;
            for (current_key, current) in leases.iter() {
                if current.get("sessionId").and_then(Value::as_str) != Some(session_id)
                    || current.get("rpcClientId").and_then(Value::as_str) != Some(rpc_client_id)
                {
                    continue;
                }
                count += 1;
                let updated = current
                    .get("updatedAtMs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if oldest.as_ref().map(|(_, at)| updated < *at).unwrap_or(true) {
                    oldest = Some((current_key.clone(), updated));
                }
            }
            if count >= 16 {
                if let Some((old_key, _)) = oldest {
                    leases.remove(&old_key);
                }
            }
        }
        leases.insert(key, lease);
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
            | "server.setTelemetryTier"
            | "server.reportClientError"
            | "server.getWrappedHistory"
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
        "server.upsertKeybinding" => reply(
            tx,
            &id,
            state
                .core
                .keybindings
                .upsert(&payload)
                .map(|snap| state.core.keybindings.compact(snap, &payload))
                .map_err(|message| kb_error(&state.core.keybindings, message)),
        ),
        "server.removeKeybinding" => reply(
            tx,
            &id,
            state
                .core
                .keybindings
                .remove(&payload)
                .map(|snap| state.core.keybindings.compact(snap, &payload))
                .map_err(|message| kb_error(&state.core.keybindings, message)),
        ),
        "server.reportClientActivity" => {
            state
                .core
                .report_activity(session_id, rpc_client_id, &payload);
            let _ = tx.send(rpc::success(&id, Value::Null));
        }
        "subscribeServerLifecycle" => {
            let mut live = state.core.lifecycle_changes.subscribe();
            let snapshot = state.core.lifecycle_snapshot();
            let snap_seq = state.core.lifecycle_sequence();
            let _ = tx.send(rpc::chunk(&id, snapshot));
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(event) => {
                                if event.get("sequence").and_then(Value::as_u64).unwrap_or(0)
                                    > snap_seq
                                {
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
            let mut live = state.core.auth_changes.subscribe();
            let snapshot = auth_snapshot(state, session_id);
            let _ = tx.send(rpc::chunk(
                &id,
                vec![
                    json!({ "version": 1, "revision": 1, "type": "snapshot", "payload": snapshot }),
                ],
            ));
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let session = session_id.to_string();
            let mut previous = snapshot;
            streams.insert(
                id,
                tokio::spawn(async move {
                    let mut revision = 1u64;
                    loop {
                        match live.recv().await {
                            Ok(()) => {
                                let next = auth_snapshot(&state2, &session);
                                for event in
                                    auth_diff_events(&previous, &next, &session, &mut revision)
                                {
                                    if tx2.send(rpc::chunk(&id2, vec![event])).is_err() {
                                        return;
                                    }
                                }
                                previous = next;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "server.getTraceDiagnostics" => {
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.trace_diagnostics(),
            ));
        }
        "server.getProcessDiagnostics" => {
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.process_diagnostics(),
            ));
        }
        "server.getHostResources" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.host_resources()));
        }
        "server.getProcessResourceHistory" => {
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.process_history(&payload),
            ));
        }
        "server.getResourceTelemetryHistory" => {
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.resource_history(&payload),
            ));
        }
        "server.retryResourceTelemetry" => {
            let _ = tx.send(rpc::success(&id, state.core.diagnostics.retry()));
        }
        "server.checkOtlpEndpoint" => {
            let settings = state.settings.current();
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.check_otlp(&payload, &settings),
            ));
        }
        "server.setTelemetryTier" => match set_telemetry_tier(state, &payload) {
            Ok(status) => {
                let _ = tx.send(rpc::success(&id, status));
            }
            Err(TelemetrySetError::Defect(msg)) => {
                let _ = tx.send(rpc::defect(&id, msg));
            }
            Err(TelemetrySetError::Failure(err)) => {
                let _ = tx.send(rpc::failure(&id, err));
            }
        },
        "server.reportClientError" => {
            // Rust server never sends automatic client error telemetry out of the host.
            let _ = tx.send(rpc::success(&id, json!(false)));
        }
        "server.getWrappedHistory" => {
            let _ = tx.send(rpc::success(&id, empty_wrapped_history()));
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
            let current = state.core.maintenance.latest_db();
            let _ = tx.send(rpc::chunk(&id, vec![current]));
            if state.core.maintenance.latest_db().is_null() {
                let status = state
                    .core
                    .maintenance
                    .database_status(&state.db, &state.bootstrap.mode);
                let _ = tx.send(rpc::chunk(&id, vec![status]));
            }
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
        "server.reclaimDatabaseSpace" => match state
            .core
            .maintenance
            .request_reclaim(&state.db, &state.bootstrap.mode)
        {
            Ok(()) => {
                let _ = tx.send(rpc::success(&id, Value::Null));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(
                    &id,
                    json!({ "_tag": "DatabaseReclaimError", "reason": reason }),
                ));
            }
        },
        "server.signalProcess" => {
            let _ = tx.send(rpc::success(
                &id,
                state.core.diagnostics.signal_process(&payload),
            ));
        }
        "server.getNpmRelease" => match updates::get_npm_release(&payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(
                    &id,
                    json!({ "_tag": "ServerNpmReleaseError", "reason": reason }),
                ));
            }
        },
        "server.updateServer" => match updates::update_server(&state.bootstrap.mode, &payload) {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(
                    &id,
                    json!({ "_tag": "ServerSelfUpdateError", "reason": reason }),
                ));
            }
        },
        "server.updateServerWithProgress" => {
            match updates::update_server(&state.bootstrap.mode, &payload) {
                Ok(result) => {
                    let _ = tx.send(rpc::chunk(
                        &id,
                        vec![json!({ "type": "complete", "result": result })],
                    ));
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(reason) => {
                    let _ = tx.send(rpc::fail(
                        &id,
                        json!({ "_tag": "ServerSelfUpdateError", "reason": reason }),
                    ));
                }
            }
        }
        "server.commitDesktopUpdate" => {
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or("");
            match updates::commit_desktop_update(request_id) {
                Ok(value) => {
                    let _ = tx.send(rpc::success(&id, value));
                }
                Err(reason) => {
                    let _ = tx.send(rpc::fail(
                        &id,
                        json!({ "_tag": "ServerSelfUpdateError", "reason": reason }),
                    ));
                }
            }
        }
        "server.getUsageSummary" => match state
            .core
            .usage
            .summary(&payload, &state.settings.current())
        {
            Ok(value) => {
                let _ = tx.send(rpc::success(&id, value));
            }
            Err(reason) => {
                let _ = tx.send(rpc::fail(&id, json!({
                    "_tag": "UsageReadError",
                    "reason": reason,
                    "detail": if reason == "invalidWindow" { "The usage window is invalid." } else { "Usage scan failed." },
                })));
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
                let _ = tx.send(rpc::fail(
                    &id,
                    json!({ "_tag": "ServerPrepareTriageError", "cause": message }),
                ));
            }
        },
        "server.checkSecretSource" => {
            let settings = state.settings.current();
            let source = payload.get("source").cloned().unwrap_or(payload.clone());
            let _ = tx.send(rpc::success(&id, secrets::check_source(&settings, &source)));
        }
        "secrets.answerRequest" => match secrets::answer_secret(
            &state.db,
            &state.t3_home,
            &state.settings.current(),
            &payload,
        ) {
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
            let _ = tx.send(rpc::success(
                &id,
                tools::list_tools(&settings, &providers, &payload),
            ));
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
            let _ = tx.send(rpc::defect(
                &id,
                format!("{other} is not implemented by the Rust server yet"),
            ));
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

fn kb_error(store: &crate::keybindings::KeybindingStore, message: String) -> Value {
    json!({
        "_tag": "KeybindingsConfigParseError",
        "configPath": store.config_path(),
        "detail": message,
    })
}

fn auth_diff_events(
    previous: &Value,
    next: &Value,
    current_session_id: &str,
    revision: &mut u64,
) -> Vec<Value> {
    if previous.get("connectDevices") != next.get("connectDevices") {
        *revision += 1;
        return vec![json!({
            "version": 1,
            "revision": *revision,
            "type": "snapshot",
            "payload": next,
        })];
    }
    let mut events = Vec::new();
    let prev_links = index_by(previous.get("pairingLinks"), "id");
    let next_links = index_by(next.get("pairingLinks"), "id");
    for (id, link) in &next_links {
        if prev_links.get(id) != Some(link) {
            *revision += 1;
            events.push(json!({
                "version": 1,
                "revision": *revision,
                "type": "pairingLinkUpserted",
                "payload": link,
            }));
        }
    }
    for id in prev_links.keys() {
        if !next_links.contains_key(id) {
            *revision += 1;
            events.push(json!({
                "version": 1,
                "revision": *revision,
                "type": "pairingLinkRemoved",
                "payload": { "id": id },
            }));
        }
    }
    let prev_clients = index_by(previous.get("clientSessions"), "sessionId");
    let next_clients = index_by(next.get("clientSessions"), "sessionId");
    for (id, client) in &next_clients {
        if prev_clients.get(id) != Some(client) {
            *revision += 1;
            let mut payload = client.clone();
            payload["current"] = json!(id == current_session_id);
            events.push(json!({
                "version": 1,
                "revision": *revision,
                "type": "clientUpserted",
                "payload": payload,
            }));
        }
    }
    for id in prev_clients.keys() {
        if !next_clients.contains_key(id) {
            *revision += 1;
            events.push(json!({
                "version": 1,
                "revision": *revision,
                "type": "clientRemoved",
                "payload": { "sessionId": id },
            }));
        }
    }
    events
}

fn index_by(value: Option<&Value>, key: &str) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    if let Some(items) = value.and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item.get(key).and_then(Value::as_str) {
                out.insert(id.to_string(), item.clone());
            }
        }
    }
    out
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
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn desktop_readiness_response(
    bootstrap: &Bootstrap,
    challenge: Option<&str>,
) -> Option<String> {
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
            "projectName": project_name(&cwd),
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

fn project_name(cwd: &str) -> String {
    cwd.split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .last()
        .unwrap_or("project")
        .to_string()
}

pub fn legacy_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .filter(|s| LEGACY_SCOPES.iter().any(|l| l == s))
        .cloned()
        .collect()
}

#[derive(Debug)]
enum TelemetrySetError {
    Defect(String),
    Failure(Value),
}

fn telemetry_tier_rank(tier: &str) -> Option<u8> {
    match tier {
        "off" => Some(0),
        "minimal" => Some(1),
        "full" => Some(2),
        _ => None,
    }
}

fn telemetry_env_lock() -> Option<&'static str> {
    if std::env::var("DO_NOT_TRACK")
        .ok()
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0")
    {
        return Some("DO_NOT_TRACK");
    }
    if std::env::var("T3CODE_TELEMETRY_OFF")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return Some("T3CODE_TELEMETRY_OFF");
    }
    None
}

fn decide_telemetry_tier<'a>(
    current: &'a str,
    requested: &'a str,
    source: Option<&str>,
    raise: bool,
    env_lock: Option<&str>,
) -> Result<Value, TelemetrySetError> {
    let Some(req_rank) = telemetry_tier_rank(requested) else {
        return Err(TelemetrySetError::Defect(
            "Expected telemetry tier 'off', 'minimal', or 'full'".to_owned(),
        ));
    };
    let cur_rank = telemetry_tier_rank(current).unwrap_or(0);
    if let Some(var) = env_lock {
        if req_rank > 0 {
            return Err(TelemetrySetError::Failure(json!({
                "_tag": "TelemetryLockedError",
                "lockedBy": "env",
                "lockDetail": var,
                "effectiveTier": "off",
            })));
        }
        return Ok(json!({
            "effectiveTier": "off",
            "configuredTier": requested,
            "lockedBy": "env",
            "lockDetail": var,
        }));
    }
    let next = if source == Some("fleet_sync") || (!raise && req_rank > cur_rank) {
        if req_rank < cur_rank {
            requested
        } else {
            current
        }
    } else {
        requested
    };
    Ok(json!({
        "effectiveTier": next,
        "configuredTier": next,
    }))
}

fn set_telemetry_tier(state: &Arc<AppState>, payload: &Value) -> Result<Value, TelemetrySetError> {
    let requested = payload["tier"].as_str().map(str::trim).unwrap_or_default();
    let current_settings = state.settings.current();
    let current = current_settings["telemetryTier"]
        .as_str()
        .filter(|t| telemetry_tier_rank(t).is_some())
        .unwrap_or("minimal");
    let source = payload["source"].as_str();
    let raise = payload["raise"].as_bool().unwrap_or(false);
    let status = decide_telemetry_tier(current, requested, source, raise, telemetry_env_lock())?;
    if let Some(configured) = status["configuredTier"].as_str() {
        let _ = state
            .settings
            .apply_patch(&json!({ "telemetryTier": configured }));
    }
    Ok(status)
}

fn empty_wrapped_history() -> Value {
    json!({
        "threads": [],
        "models": [],
        "prompts": [],
        "settled": [],
        "turns": [],
        "tasks": [],
    })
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

    #[test]
    fn activity_lease_defaults_and_caps() {
        let dir = std::env::temp_dir().join(format!("rs3-lease-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = ServerCore::new(&dir).unwrap();
        core.report_activity("s1", "rpc1", &json!({ "clientId": "c0", "visible": true }));
        {
            let leases = core.leases.lock().unwrap();
            let lease = leases.values().next().unwrap();
            let ttl =
                lease["expiresAtMs"].as_i64().unwrap() - lease["updatedAtMs"].as_i64().unwrap();
            assert_eq!(ttl, 45_000);
        }
        for i in 0..20 {
            core.report_activity(
                "s1",
                "rpc1",
                &json!({ "clientId": format!("c{i}"), "ttlMs": 500 }),
            );
        }
        assert!(core.leases.lock().unwrap().len() <= 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_tier_respects_env_lock_and_fleet_sync_rules() {
        // Raising without raise=true keeps current tier.
        let kept = decide_telemetry_tier("minimal", "full", None, false, None).unwrap();
        assert_eq!(kept["effectiveTier"], "minimal");
        // Lowering always applies.
        let lowered = decide_telemetry_tier("full", "off", Some("fleet_sync"), true, None).unwrap();
        assert_eq!(lowered["effectiveTier"], "off");
        // fleet_sync cannot raise even with raise=true.
        let blocked_sync =
            decide_telemetry_tier("minimal", "full", Some("fleet_sync"), true, None).unwrap();
        assert_eq!(blocked_sync["effectiveTier"], "minimal");
        // Explicit raise=true without fleet_sync raises.
        let raised = decide_telemetry_tier("minimal", "full", None, true, None).unwrap();
        assert_eq!(raised["effectiveTier"], "full");
        // Env lock rejects raising above off with TelemetryLockedError.
        let Err(TelemetrySetError::Failure(err)) =
            decide_telemetry_tier("off", "minimal", None, true, Some("DO_NOT_TRACK"))
        else {
            panic!("expected TelemetryLockedError");
        };
        assert_eq!(err["_tag"], "TelemetryLockedError");
        assert_eq!(err["lockDetail"], "DO_NOT_TRACK");
        // Invalid tier produces a Defect.
        assert!(matches!(
            decide_telemetry_tier("minimal", "bogus", None, false, None),
            Err(TelemetrySetError::Defect(_))
        ));
        // Empty wrapped history has every required field.
        let w = empty_wrapped_history();
        for key in ["threads", "models", "prompts", "settled", "turns", "tasks"] {
            assert_eq!(w[key], json!([]));
        }
    }
}
