use crate::auth::iso;
use crate::state::AppState;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

enum Out {
    Text(String),
    Close,
}

pub async fn handle_socket(state: Arc<AppState>, socket: WebSocket, session_id: String) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();

    let writer = tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            match out {
                Out::Text(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Out::Close => {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    });

    // Long-lived streams: request id -> subscription task.
    let mut streams: HashMap<ReqId, tokio::task::JoinHandle<()>> = HashMap::new();

    while let Some(Ok(msg)) = stream.next().await {
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
            Message::Close(_) => break,
            _ => continue,
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let messages: Vec<Value> = match parsed {
            Value::Array(items) => items,
            other => vec![other],
        };
        for m in messages {
            let tag = m.get("_tag").and_then(Value::as_str).unwrap_or("");
            match tag {
                "Ping" => {
                    let _ = tx.send(Out::Text(json!({ "_tag": "Pong" }).to_string()));
                }
                "Ack" | "Eof" => {}
                "Interrupt" => {
                    if let Some(id) = request_id(&m) {
                        if let Some(handle) = streams.remove(&id) {
                            handle.abort();
                        }
                    }
                }
                "Request" => {
                    let Some(id) = request_id(&m) else { continue };
                    let method = m.get("tag").and_then(Value::as_str).unwrap_or("").to_string();
                    let payload = m.get("payload").cloned().unwrap_or(Value::Null);
                    eprintln!("[rs3-server] rpc request {}: {method} {}", id.0, payload.to_string().chars().take(300).collect::<String>());
                    handle_request(&state, &tx, &mut streams, id, &method, payload, &session_id);
                }
                _ => {}
            }
        }
    }

    for (_, handle) in streams {
        handle.abort();
    }
    let _ = tx.send(Out::Close);
    let _ = writer.await;
}

/// Request ids are echoed back exactly as received (numbers stay numbers).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReqId(String);

impl ReqId {
    fn json(&self) -> Value {
        serde_json::from_str(&self.0).unwrap_or(Value::Null)
    }
}

fn request_id(m: &Value) -> Option<ReqId> {
    match m.get("id").or_else(|| m.get("requestId")) {
        Some(v @ Value::String(_)) | Some(v @ Value::Number(_)) => Some(ReqId(v.to_string())),
        _ => None,
    }
}

fn success(id: &ReqId, value: Value) -> Out {
    Out::Text(
        json!({ "_tag": "Exit", "requestId": id.json(), "exit": { "_tag": "Success", "value": value } })
            .to_string(),
    )
}

fn chunk(id: &ReqId, values: Vec<Value>) -> Out {
    Out::Text(json!({ "_tag": "Chunk", "requestId": id.json(), "values": values }).to_string())
}

fn defect(id: &ReqId, message: String) -> Out {
    Out::Text(
        json!({
            "_tag": "Exit",
            "requestId": id.json(),
            "exit": { "_tag": "Failure", "cause": [{ "_tag": "Die", "defect": message }] }
        })
        .to_string(),
    )
}

fn handle_request(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
    session_id: &str,
) {
    if crate::providers::handles_rpc(method) {
        dispatch_provider_rpc(state, tx, streams, id, method, payload, session_id);
        return;
    }
    match method {
        "server.probe" => {
            let _ = tx.send(success(&id, json!({ "serverTime": iso(crate::auth::now_ms()) })));
        }
        "server.getConfig" => {
            let _ = tx.send(success(&id, state.server_config()));
        }
        "server.getSettings" => {
            let _ = tx.send(success(&id, state.settings.current()));
        }
        "server.updateSettings" => {
            let patch = payload.get("patch").cloned().unwrap_or(Value::Null);
            let settings = state.settings.apply_patch(&patch);
            let _ = tx.send(success(&id, settings));
        }
        "server.reportClientActivity" => {
            let _ = tx.send(success(&id, Value::Null));
        }
        "orchestration.subscribeShell" => {
            let mut values = vec![state.shell_snapshot()];
            if payload.get("requestCompletionMarker").and_then(Value::as_bool) == Some(true) {
                values.push(json!({ "kind": "synchronized", "throughSequence": state.db.max_sequence() }));
            }
            let _ = tx.send(chunk(&id, values));
            // Forward later shell changes (project updates) until the client interrupts.
            let mut changes = state.shell_changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match changes.recv().await {
                        Ok(item) => {
                            if tx2.send(chunk(&id2, vec![item])).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
        }
        "subscribeServerConfig" => {
            let _ = tx.send(chunk(
                &id,
                vec![json!({ "version": 1, "type": "snapshot", "config": state.server_config() })],
            ));
            let mut changes = state.settings.changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                while let Ok(settings) = changes.recv().await {
                    let event = json!({ "version": 1, "type": "settingsUpdated", "payload": { "settings": settings } });
                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                        break;
                    }
                }
            });
            streams.insert(id, handle);
        }
        "server.refreshProviders" => {
            // Providers are served from the cached statuses; no live checks yet.
            let providers = if payload.get("modelCatalogOnly").and_then(Value::as_bool) == Some(true)
                || payload.get("limitsOnly").and_then(Value::as_bool) == Some(true)
                || payload.get("omitProviders").and_then(Value::as_bool) == Some(true)
            {
                json!([])
            } else {
                state
                    .server_config()
                    .get("providers")
                    .cloned()
                    .unwrap_or_else(|| json!([]))
            };
            let _ = tx.send(success(&id, json!({ "providers": providers })));
        }
        "preview.reportProfiles" => {
            let _ = tx.send(success(&id, Value::Null));
        }
        "subscribePreviewEvents" | "subscribeProjectClones" | "subscribeAuthAccess" => {
            // Stay open without emitting: these streams only carry later changes.
            streams.insert(id, tokio::spawn(async {}));
        }
        "filesystem.browse" => {
            let partial = payload.get("partialPath").and_then(Value::as_str).unwrap_or("~");
            match browse_filesystem(partial, payload.get("cwd").and_then(Value::as_str)) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(message) => {
                    let _ = tx.send(defect(&id, message));
                }
            }
        }
        "projects.ensureScratch" => {
            let root = state.t3_home.join("scratch");
            let _ = std::fs::create_dir_all(&root);
            let root_str = root.to_string_lossy().into_owned();
            let existing = state.db.project_id_by_root(&root_str);
            let project_id = match existing {
                Some(id) => id,
                None => {
                    let new_id = uuid::Uuid::new_v4().to_string();
                    let mutation = json!({
                        "type": "project.create",
                        "commandId": format!("scratch-project:{new_id}"),
                        "projectId": new_id,
                        "title": "No project",
                        "workspaceRoot": root_str,
                    });
                    match state.db.mutate_project(&mutation, &crate::auth::iso(crate::auth::now_ms())) {
                        Ok((sequence, _)) => {
                            if let Some(project) = state.db.project(&new_id) {
                                let _ = state.shell_changes.send(json!({
                                    "kind": "project.updated", "sequence": sequence, "project": project,
                                }));
                            }
                            new_id
                        }
                        Err(message) => {
                            let _ = tx.send(defect(&id, message));
                            return;
                        }
                    }
                }
            };
            let _ = tx.send(success(&id, json!({ "projectId": project_id })));
        }
        "server.discoverSourceControl" => {
            let _ = tx.send(success(
                &id,
                json!({ "versionControlSystems": [], "sourceControlProviders": [] }),
            ));
        }
        "projects.readFile" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let rel = payload.get("relativePath").and_then(Value::as_str).unwrap_or("");
            let allow_missing = payload.get("allowMissing").and_then(Value::as_bool) == Some(true);
            let path = {
                let rp = std::path::Path::new(rel);
                if rp.is_absolute() { rp.to_path_buf() } else { std::path::Path::new(cwd).join(rp) }
            };
            const MAX: usize = 1024 * 1024;
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let truncated = bytes.len() > MAX;
                    let slice = if truncated { &bytes[..MAX] } else { &bytes[..] };
                    let _ = tx.send(success(&id, json!({
                        "relativePath": rel,
                        "contents": String::from_utf8_lossy(slice),
                        "byteLength": bytes.len(),
                        "truncated": truncated,
                        "exists": true,
                    })));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && allow_missing => {
                    let _ = tx.send(success(&id, json!({
                        "relativePath": rel,
                        "contents": "",
                        "byteLength": 0,
                        "truncated": false,
                        "exists": false,
                    })));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, format!("cannot read {}: {e}", path.display())));
                }
            }
        }
        "preview.list" => {
            let _ = tx.send(success(&id, json!({ "sessions": [], "serverEpoch": "rs3-server", "revision": 0 })));
        }
        "peerLinks.names" => {
            let _ = tx.send(success(&id, json!({ "links": [] })));
        }
        "server.getProviderRuntimeModeLimits" => {
            let _ = tx.send(success(&id, json!({ "limits": [] })));
        }
        "scheduledTasks.subscribe" => {
            let tz = std::env::var("TZ").unwrap_or_default();
            let mut v = json!({ "tasks": [] });
            if !tz.is_empty() {
                v["timeZone"] = json!(tz);
            }
            let _ = tx.send(chunk(&id, vec![v]));
            streams.insert(id, tokio::spawn(async {}));
        }
        "orchestration.subscribePromptSuggestion" => {
            let _ = tx.send(chunk(&id, vec![Value::Null]));
            streams.insert(id, tokio::spawn(async {}));
        }
        "subscribeWorktreeSetup" => {
            let _ = tx.send(chunk(&id, vec![Value::Null]));
            streams.insert(id, tokio::spawn(async {}));
        }
        "worktreeSetup.cancel" => {
            let _ = tx.send(success(&id, json!({ "cancelled": false })));
        }
        "workspace.taskFolder" => {
            let _ = tx.send(success(&id, json!({ "taskFolder": null })));
        }
        "subscribeDeviceState" => {
            let _ = tx.send(chunk(
                &id,
                vec![json!({
                    "hostStatus": "disabled",
                    "hostStatuses": {},
                    "hosts": [],
                    "devices": [],
                    "sessions": [],
                    "onboardingCompleted": false,
                    "agentAccessEnabled": false,
                    "hubBasePath": "",
                    "revision": 0,
                })],
            ));
            streams.insert(id, tokio::spawn(async {}));
        }
        "subscribeDiscoveredLocalServers" => {
            let configured: Vec<String> = payload
                .get("configuredUrls")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                let mut last: Option<Value> = None;
                loop {
                    let snapshot = crate::discovered::scan(&state2.terminals, &configured).await;
                    let servers = snapshot.get("servers").cloned();
                    if last != servers {
                        last = servers;
                        if tx2.send(chunk(&id2, vec![snapshot])).is_err() {
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if tx2.is_closed() {
                        break;
                    }
                }
            });
            streams.insert(id, handle);
        }
        "subscribeHtmlPreviewTheme" => {
            // Stay open without emitting until this area is implemented.
            streams.insert(id, tokio::spawn(async {}));
        }
        "subscribeTerminalMetadata" => {
            let _ = tx.send(chunk(&id, vec![crate::terminal::metadata_snapshot(&state.terminals)]));
            let mut meta = state.terminals.metadata.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match meta.recv().await {
                        Ok(item) => {
                            if tx2.send(chunk(&id2, vec![item])).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
        }
        "terminal.open" => match crate::terminal::open(&state.terminals, &payload) {
            Ok(snap) => {
                let _ = tx.send(success(&id, snap));
            }
            Err(e) => {
                let _ = tx.send(defect(&id, e));
            }
        },
        "terminal.attach" | "terminal.observe" => {
            let terminals = state.terminals.clone();
            let mut events = terminals.events.subscribe();
            let opened = if method == "terminal.attach" || crate::terminal::get(&terminals, &payload).is_none() {
                crate::terminal::open(&terminals, &payload)
            } else {
                crate::terminal::get(&terminals, &payload)
                    .map(|s| crate::terminal::snapshot(&s.lock().unwrap()))
                    .ok_or_else(|| "terminal not found".to_string())
            };
            match opened {
                Ok(snap) => {
                    let _ = tx.send(chunk(&id, vec![json!({ "type": "snapshot", "snapshot": snap })]));
                    let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
                    let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default").to_string();
                    let tx2 = tx.clone();
                    let id2 = id.clone();
                    let handle = tokio::spawn(async move {
                        loop {
                            match events.recv().await {
                                Ok(item) => {
                                    let same = item.get("threadId").and_then(Value::as_str) == Some(thread_id.as_str())
                                        && item.get("terminalId").and_then(Value::as_str) == Some(terminal_id.as_str());
                                    if same && item.get("type").and_then(Value::as_str) != Some("started")
                                        && tx2.send(chunk(&id2, vec![item])).is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });
                    streams.insert(id, handle);
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        "terminal.write" => {
            let _ = crate::terminal::write(&state.terminals, &payload);
            let _ = tx.send(success(&id, Value::Null));
        }
        "terminal.resize" => {
            crate::terminal::resize(&state.terminals, &payload);
            let _ = tx.send(success(&id, Value::Null));
        }
        "terminal.clear" => {
            crate::terminal::clear(&state.terminals, &payload);
            let _ = tx.send(success(&id, Value::Null));
        }
        "terminal.close" => {
            crate::terminal::close(&state.terminals, &payload);
            let _ = tx.send(success(&id, Value::Null));
        }
        "subscribeVcsStatus" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".").to_string();
            let omit = payload.get("omitWorkingTreeFiles").and_then(Value::as_bool).unwrap_or(false);
            let (local, remote) = crate::vcs::status(&cwd, omit);
            let _ = tx.send(chunk(&id, vec![json!({ "_tag": "snapshot", "local": local, "remote": remote })]));
            let mut refresh = state.vcs_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                let mut last = (local, remote);
                loop {
                    match refresh.recv().await {
                        Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let next = crate::vcs::status(&cwd, omit);
                            if next != last {
                                let _ = tx2.send(chunk(&id2, vec![json!({ "_tag": "localUpdated", "local": next.0 })]));
                                let _ = tx2.send(chunk(&id2, vec![json!({ "_tag": "remoteUpdated", "remote": next.1 })]));
                                last = next;
                            }
                        }
                        Err(_) => break,
                    }
                    if tx2.is_closed() {
                        break;
                    }
                }
            });
            streams.insert(id, handle);
        }
        "subscribeVcsBranch" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".").to_string();
            let _ = tx.send(chunk(&id, vec![crate::vcs::branch(&cwd)]));
            let mut refresh = state.vcs_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                let mut last = crate::vcs::branch(&cwd);
                loop {
                    match refresh.recv().await {
                        Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let next = crate::vcs::branch(&cwd);
                            if next != last {
                                if tx2.send(chunk(&id2, vec![next.clone()])).is_err() {
                                    break;
                                }
                                last = next;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
        }
        "vcs.refreshStatus" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let _ = state.vcs_refresh.send(());
            if payload.get("omitResult").and_then(Value::as_bool) == Some(true) {
                let _ = tx.send(success(&id, json!({ "omitted": true })));
            } else {
                let _ = tx.send(success(&id, crate::vcs::full_status(cwd)));
            }
        }
        "vcs.refreshBranch" => {
            let _ = state.vcs_refresh.send(());
            let _ = tx.send(success(&id, Value::Null));
        }
        "assets.createUrl" => {
            match crate::assets::create_url(state, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        "orchestration.launchThread" => {
            match crate::threads::launch_thread(state, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(message) => {
                    let _ = tx.send(defect(&id, message));
                }
            }
        }
        "orchestration.dispatchCommand" => {
            match crate::threads::dispatch_command(state, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(message) => {
                    let _ = tx.send(defect(&id, message));
                }
            }
        }
        "orchestration.getThreadProjection" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            match state.db.thread_projection(thread_id) {
                Some(v) => {
                    let _ = tx.send(success(&id, v));
                }
                None => {
                    let _ = tx.send(defect(&id, format!("thread {thread_id} not found")));
                }
            }
        }
        "orchestration.subscribeThread" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            match state.db.thread_projection(&thread_id) {
                Some(projection) => {
                    let _ = tx.send(chunk(
                        &id,
                        vec![json!({
                            "kind": "snapshot",
                            "snapshotSequence": state.db.max_sequence(),
                            "projection": projection,
                        })],
                    ));
                    if payload.get("requestCompletionMarker").and_then(Value::as_bool) == Some(true) {
                        let _ = tx.send(chunk(&id, vec![json!({ "kind": "synchronized" })]));
                    }
                    let mut changes = state.thread_changes.subscribe();
                    let tx2 = tx.clone();
                    let id2 = id.clone();
                    let handle = tokio::spawn(async move {
                        loop {
                            match changes.recv().await {
                                Ok((tid, item)) => {
                                    if tid == thread_id && tx2.send(chunk(&id2, vec![item])).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });
                    streams.insert(id, handle);
                }
                None => {
                    let _ = tx.send(defect(&id, format!("thread {thread_id} not found")));
                }
            }
        }
        "orchestration.getArchivedShellSnapshot" => {
            let _ = tx.send(success(
                &id,
                json!({
                    "schemaVersion": 2,
                    "snapshotSequence": state.db.max_sequence(),
                    "projects": [],
                    "threads": state.db.threads(true),
                }),
            ));
        }
        "subscribeServerLifecycle" => {
            let _ = tx.send(chunk(
                &id,
                vec![json!({
                    "version": 1,
                    "sequence": 1,
                    "type": "welcome",
                    "payload": {
                        "environment": state.environment(),
                        "cwd": std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| ".".into()),
                        "projectName": "rs3code",
                    }
                })],
            ));
            streams.insert(id, tokio::spawn(async {}));
        }
        other if is_stream_method(other) => {
            // Unknown stream: send an empty first chunk is unsafe, so fail the
            // request with a defect the client surfaces instead of hanging.
            eprintln!("[rs3-server] unimplemented stream RPC: {other}");
            let _ = tx.send(defect(
                &id,
                format!("{other} is not implemented by the Rust server yet"),
            ));
        }
        other => {
            eprintln!("[rs3-server] unimplemented RPC: {other}");
            let _ = tx.send(defect(
                &id,
                format!("{other} is not implemented by the Rust server yet"),
            ));
        }
    }
}

fn dispatch_provider_rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
    session_id: &str,
) {
    let state = state.clone();
    let tx = tx.clone();
    let method = method.to_string();
    let owner = session_id.to_string();
    if method == "subscribeServerConfig"
        || method == "provider.auth.subscribe"
        || method == "provider.install.subscribe"
        || method == "provider.chatgpt.handoff.subscribe"
    {
        let tx2 = tx.clone();
        let id2 = id.clone();
        let method2 = method.clone();
        let handle = tokio::spawn(async move {
            match crate::providers::dispatch(&state, &owner, &method2, payload).await {
                Ok(crate::providers::RpcOut::Stream(first) | crate::providers::RpcOut::Value(first)) => {
                    let chunk_value = if method2 == "subscribeServerConfig" {
                        first
                    } else {
                        first
                    };
                    if tx2.send(chunk(&id2, vec![chunk_value])).is_err() {
                        return;
                    }
                    if method2 == "subscribeServerConfig" {
                        let mut settings = state.settings.changes.subscribe();
                        let mut providers = state.providers.changes.subscribe();
                        loop {
                            tokio::select! {
                                Ok(settings) = settings.recv() => {
                                    let event = json!({ "version": 1, "type": "settingsUpdated", "payload": { "settings": settings } });
                                    if tx2.send(chunk(&id2, vec![event])).is_err() { break; }
                                }
                                Ok(_) = providers.recv() => {
                                    let event = json!({ "version": 1, "type": "snapshot", "config": state.providers.server_config(&state).await });
                                    if tx2.send(chunk(&id2, vec![event])).is_err() { break; }
                                }
                                else => break,
                            }
                        }
                    } else if method2 == "provider.auth.subscribe" {
                        let mut events = state.providers.manage.auth_events.subscribe();
                        loop {
                            match events.recv().await {
                                Ok(event) => {
                                    if tx2.send(chunk(&id2, vec![event])).is_err() { break; }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    } else if method2 == "provider.install.subscribe" {
                        let mut events = state.providers.manage.install_events.subscribe();
                        loop {
                            match events.recv().await {
                                Ok(event) => {
                                    if tx2.send(chunk(&id2, vec![event])).is_err() { break; }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    }
                }
                Err(message) => {
                    let _ = tx2.send(defect(&id2, message));
                }
            }
        });
        streams.insert(id, handle);
        return;
    }
    tokio::spawn(async move {
        match crate::providers::dispatch(&state, &owner, &method, payload).await {
            Ok(crate::providers::RpcOut::Value(value) | crate::providers::RpcOut::Stream(value)) => {
                let _ = tx.send(success(&id, value));
            }
            Err(message) => {
                let _ = tx.send(defect(&id, message));
            }
        }
    });
}

fn is_stream_method(method: &str) -> bool {
    method.starts_with("subscribe")
        || method.contains(".subscribe")
        || method.ends_with(".attach")
        || method.ends_with(".observe")
}

fn home_dir() -> std::path::PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

fn expand_home(p: &str) -> String {
    if p == "~" {
        home_dir().to_string_lossy().into_owned()
    } else if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        home_dir().join(rest).to_string_lossy().into_owned()
    } else {
        p.to_string()
    }
}

/// Lists directories for the folder picker, mirroring the TS filesystem.browse behaviour.
fn browse_filesystem(partial: &str, cwd: Option<&str>) -> Result<Value, String> {
    use std::path::{Path, PathBuf};
    let partial = partial.trim();
    let relative = !(Path::new(partial).is_absolute()
        || partial.starts_with('~')
        || (partial.len() >= 2 && partial.as_bytes()[1] == b':'));
    let target: PathBuf = if relative {
        let cwd = cwd.ok_or_else(|| format!("A current project is required to browse relative workspace path '{partial}'."))?;
        Path::new(&expand_home(cwd)).join(partial)
    } else {
        PathBuf::from(expand_home(partial))
    };
    let ends_with_sep = partial.ends_with('/') || partial.ends_with('\\') || partial == "~";
    let (parent, prefix) = if ends_with_sep {
        (target.clone(), String::new())
    } else {
        (
            target.parent().map(Path::to_path_buf).unwrap_or_else(|| target.clone()),
            target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        )
    };
    let show_hidden = ends_with_sep || prefix.starts_with('.');
    let lower_prefix = prefix.to_lowercase();
    let mut entries: Vec<(String, String)> = Vec::new();
    match std::fs::read_dir(&parent) {
        Ok(rd) => {
            for dirent in rd.flatten() {
                let name = dirent.file_name().to_string_lossy().into_owned();
                if !name.to_lowercase().starts_with(&lower_prefix)
                    || (!show_hidden && name.starts_with('.'))
                    || name.trim_end() != name
                {
                    continue;
                }
                let full = parent.join(&name);
                let ft = dirent.file_type().ok();
                let is_dir = ft.map(|t| t.is_dir()).unwrap_or(false)
                    || (ft.map(|t| t.is_symlink()).unwrap_or(false) && full.is_dir());
                if is_dir {
                    entries.push((name, full.to_string_lossy().into_owned()));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(e) => return Err(format!("cannot read directory {}: {e}", parent.display())),
    }
    entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Ok(json!({
        "parentPath": parent.to_string_lossy(),
        "entries": entries.into_iter().map(|(name, fullPath)| json!({ "name": name, "fullPath": fullPath })).collect::<Vec<_>>(),
    }))
}
