use crate::auth::iso;
pub(crate) use crate::rpc_out::{chunk, defect, success, Out, ReqId};
use crate::state::AppState;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

pub async fn handle_socket(state: Arc<AppState>, socket: WebSocket, owner: String) {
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
                    let method = m
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let payload = m.get("payload").cloned().unwrap_or(Value::Null);
                    if payload["type"] == "runtime-request.respond"
                        || matches!(
                            method.as_str(),
                            "secrets.answerRequest"
                                | "server.checkSecretSource"
                                | "server.updateProvider"
                        )
                    {
                        eprintln!("[rs3-server] rpc request {}: {method}", id.0);
                    } else {
                        eprintln!(
                            "[rs3-server] rpc request {}: {method} {}",
                            id.0,
                            payload.to_string().chars().take(300).collect::<String>()
                        );
                    }
                    handle_request(
                        &state,
                        &tx,
                        &mut streams,
                        id,
                        &owner,
                        &method,
                        payload,
                        &owner,
                    );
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

fn request_id(m: &Value) -> Option<ReqId> {
    match m.get("id").or_else(|| m.get("requestId")) {
        Some(v @ Value::String(_)) | Some(v @ Value::Number(_)) => Some(ReqId(v.to_string())),
        _ => None,
    }
}

pub(crate) fn failure(id: &ReqId, error: Value) -> Out {
    Out::Text(
        json!({"_tag":"Exit","requestId":id.json(),
        "exit":{"_tag":"Failure","cause":[{"_tag":"Fail","error":error}]}})
        .to_string(),
    )
}

pub(crate) fn fail(id: &ReqId, error: Value) -> Out {
    Out::Text(
        json!({
            "_tag": "Exit",
            "requestId": id.json(),
            "exit": { "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": error }] }
        })
        .to_string(),
    )
}

fn handle_request(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    owner: &str,
    method: &str,
    payload: Value,
    session_id: &str,
) {
    if crate::server_core::handles(method) {
        let rpc_client_id = id.0.clone();
        crate::server_core::handle(
            state,
            tx,
            streams,
            id,
            method,
            payload,
            session_id,
            &rpc_client_id,
        );
        return;
    }
    if crate::git_dispatch::is_git_method(method) {
        crate::git_dispatch::handle(state, tx, streams, id, method, payload);
        return;
    }
    match method {
        "server.probe" => {
            let _ = tx.send(success(
                &id,
                json!({ "serverTime": iso(crate::auth::now_ms()) }),
            ));
        }
        "server.getConfig" => {
            crate::claude::Claude::ensure_probed(state);
            let (state, tx, id) = (state.clone(), tx.clone(), id.clone());
            tokio::spawn(async move {
                if state
                    .providers
                    .try_snapshots()
                    .map(|s| s.is_empty())
                    .unwrap_or(true)
                {
                    state.providers.refresh_all(&state).await;
                }
                let _ = tx.send(success(&id, state.server_config()));
            });
        }
        "server.getSettings" => {
            let _ = tx.send(success(&id, state.settings.current()));
        }
        "server.updateSettings" => {
            let patch = payload.get("patch").cloned().unwrap_or(Value::Null);
            let settings = state.settings.apply_patch(&patch);
            let _ = tx.send(success(&id, settings));
        }
        "orchestration.subscribeShell" => {
            crate::orchestration_shell::subscribe(state, tx, streams, id, payload);
        }
        "subscribeServerConfig" => {
            crate::claude::Claude::ensure_probed(state);
            let _ = tx.send(chunk(
                &id,
                vec![json!({ "version": 1, "type": "snapshot", "config": state.server_config() })],
            ));
            let mut changes = state.settings.changes.subscribe();
            let mut catalog = state.codex.catalog.changes.subscribe();
            let mut claude = state.claude.subscribe_providers();
            let mut others = state.providers.changes.subscribe();
            let mut keybindings = state.core.keybindings.changes.subscribe();
            let (state, tx2, id2) = (state.clone(), tx.clone(), id.clone());
            let handle = tokio::spawn(async move {
                if state
                    .providers
                    .try_snapshots()
                    .map(|s| s.is_empty())
                    .unwrap_or(true)
                {
                    state.providers.refresh_all(&state).await;
                    let event = json!({"version":1,"type":"providerStatuses","payload":{"providers":state.server_config()["providers"]}});
                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                        return;
                    }
                }
                loop {
                    tokio::select! {
                        event = crate::codex_catalog::config_change(&state, &mut changes, &mut catalog) => {
                            let Some(event) = event else { break };
                            if tx2.send(chunk(&id2, vec![event])).is_err() {
                                break;
                            }
                        }
                        change = claude.recv() => {
                            match change {
                                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    let event = json!({"version":1,"type":"providerStatuses","payload":{"providers":state.server_config()["providers"]}});
                                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        change = others.recv() => {
                            match change {
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    let event = json!({"version":1,"type":"providerStatuses","payload":{"providers":state.server_config()["providers"]}});
                                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        change = keybindings.recv() => {
                            match change {
                                Ok(payload) => {
                                    let event = json!({ "version": 1, "type": "keybindingsUpdated", "payload": payload });
                                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    }
                }
            });
            streams.insert(id, handle);
        }
        "server.updateProvider" => {
            let scope = "providers:manage";
            if !state.db.session_has_scope(session_id, scope) {
                let _ = tx.send(failure(&id, json!({
                    "_tag": "EnvironmentAuthorizationError",
                    "requiredScope": scope,
                    "message": format!("The authenticated token is missing required scope: {scope}.")
                })));
                return;
            }
            let (state, tx) = (state.clone(), tx.clone());
            tokio::spawn(async move {
                let response =
                    match crate::providers::update::update_provider(&state, &payload).await {
                        Ok(value) => success(&id, value),
                        Err(error) => failure(&id, error),
                    };
                let _ = tx.send(response);
            });
        }
        "server.refreshProviders" => {
            let (state, tx) = (state.clone(), tx.clone());
            tokio::spawn(async move {
                crate::claude::Claude::ensure_probed(&state);
                if let Some(instance_id) = payload.get("instanceId").and_then(Value::as_str) {
                    state.providers.refresh_instance(&state, instance_id).await;
                } else {
                    state.providers.refresh_all(&state).await;
                }
                let workspace = crate::claude::refresh_live(&state, &payload).await;
                let mut result = crate::codex_catalog::refresh(&state, &payload).await;
                if let Some((instance, fields)) = workspace {
                    if let Some(providers) =
                        result.get_mut("providers").and_then(Value::as_array_mut)
                    {
                        if let Some(provider) =
                            providers.iter_mut().find(|p| p["instanceId"] == instance)
                        {
                            if let Some(obj) = provider.as_object_mut() {
                                for (key, value) in fields.as_object().into_iter().flatten() {
                                    obj.insert(key.clone(), value.clone());
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(success(&id, result));
            });
        }
        "attachments.createUploadUrl" | "attachments.delete" | "assets.persistChatAttachments" => {
            crate::claude::attachment_rpc(state, tx, id, method, payload)
        }
        "provider.consumeResetCredit" => {
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if crate::claude::is_claude_instance(state, instance_id) {
                crate::claude::reset_credit_rpc(state, tx, id, payload);
            } else {
                dispatch_provider_rpc(state, tx, streams, id, method, payload, owner);
            }
        }
        method if method.starts_with("provider.auth.") => {
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if crate::claude::is_claude_instance(state, instance_id) {
                if let Some(handle) = crate::claude::auth_rpc(
                    state,
                    tx,
                    id.clone(),
                    owner,
                    &method["provider.auth.".len()..],
                    payload,
                ) {
                    streams.insert(id, handle);
                }
            } else {
                dispatch_provider_rpc(state, tx, streams, id, method, payload, owner);
            }
        }
        method
            if crate::preview::handle_rpc(
                state,
                tx,
                streams,
                id.clone(),
                method,
                payload.clone(),
            ) => {}
        method
            if crate::devices::handle_rpc(
                state,
                tx,
                streams,
                id.clone(),
                method,
                payload.clone(),
            ) => {}
        "filesystem.browse" => {
            let partial = payload
                .get("partialPath")
                .and_then(Value::as_str)
                .unwrap_or("~");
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
                    match state
                        .db
                        .mutate_project(&mutation, &crate::auth::iso(crate::auth::now_ms()))
                    {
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
        "projects.readFile" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let rel = payload
                .get("relativePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let allow_missing = payload.get("allowMissing").and_then(Value::as_bool) == Some(true);
            let path = {
                let rp = std::path::Path::new(rel);
                if rp.is_absolute() {
                    rp.to_path_buf()
                } else {
                    std::path::Path::new(cwd).join(rp)
                }
            };
            const MAX: usize = 1024 * 1024;
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let truncated = bytes.len() > MAX;
                    let slice = if truncated { &bytes[..MAX] } else { &bytes[..] };
                    let _ = tx.send(success(
                        &id,
                        json!({
                            "relativePath": rel,
                            "contents": String::from_utf8_lossy(slice),
                            "byteLength": bytes.len(),
                            "truncated": truncated,
                            "exists": true,
                        }),
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && allow_missing => {
                    let _ = tx.send(success(
                        &id,
                        json!({
                            "relativePath": rel,
                            "contents": "",
                            "byteLength": 0,
                            "truncated": false,
                            "exists": false,
                        }),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, format!("cannot read {}: {e}", path.display())));
                }
            }
        }
        "server.getProviderRuntimeModeLimits" => {
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let limits = if crate::claude::is_claude_instance(state, instance_id) {
                crate::claude::runtime_mode_limits(state, &payload)
            } else {
                crate::providers::runtime_mode_limits(state, &payload)
            };
            let _ = tx.send(success(&id, limits));
        }
        "scheduledTasks.subscribe" => {
            let _ = tx.send(chunk(
                &id,
                vec![crate::scheduled_tasks::list_snapshot(state)],
            ));
            let mut changes = state.scheduled_changes.subscribe();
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
        "orchestration.subscribePromptSuggestion" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let _ = tx.send(chunk(
                &id,
                vec![state.prompt_suggestions.payload(state, &thread_id)],
            ));
            let mut changes = state.prompt_suggestions.changes.subscribe();
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match changes.recv().await {
                        Ok((changed, _)) if changed == thread_id => {
                            let value = state2.prompt_suggestions.payload(&state2, &thread_id);
                            if tx2.send(chunk(&id2, vec![value])).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
        }
        "scheduledTasks.runNow" => {
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            tokio::spawn(async move {
                match crate::scheduled_tasks::run_now(state2, &payload).await {
                    Ok(v) => {
                        let _ = tx2.send(success(&id2, v));
                    }
                    Err(message) => {
                        let _ = tx2.send(defect(&id2, message));
                    }
                }
            });
        }
        "scheduledTasks.upsert"
        | "scheduledTasks.setEnabled"
        | "scheduledTasks.delete"
        | "scheduledTasks.rotateWebhookToken"
        | "scheduledTasks.listWebhookDeliveries"
        | "scheduledTasks.getWebhookDelivery" => {
            match crate::scheduled_tasks::rpc_request(state, method, &payload) {
                Some(Ok(v)) => {
                    let _ = tx.send(success(&id, v));
                }
                Some(Err(message)) => {
                    let _ = tx.send(defect(&id, message));
                }
                None => {
                    let _ = tx.send(defect(
                        &id,
                        format!("{method} is not implemented by the Rust server yet"),
                    ));
                }
            }
        }
        "preview.stopLocalServer" => {
            let pid = payload.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let port = payload.get("port").and_then(Value::as_u64).unwrap_or(0) as u16;
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            tokio::spawn(async move {
                match crate::discovered::stop_server(&state2.terminals, pid, port).await {
                    Ok(()) => {
                        let _ = tx2.send(success(&id2, Value::Null));
                    }
                    Err(reason) => {
                        let _ = tx2.send(defect(&id2, reason));
                    }
                }
            });
        }
        "subscribeDiscoveredLocalServers" => {
            let configured: Vec<String> = payload
                .get("configuredUrls")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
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
        "subscribeTerminalMetadata" => {
            let _ = tx.send(chunk(
                &id,
                vec![crate::terminal::metadata_snapshot(&state.terminals)],
            ));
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
            let opened = if method == "terminal.attach"
                || crate::terminal::get(&terminals, &payload).is_none()
            {
                crate::terminal::open(&terminals, &payload)
            } else {
                crate::terminal::get(&terminals, &payload)
                    .map(|s| crate::terminal::snapshot(&s.lock().unwrap()))
                    .ok_or_else(|| "terminal not found".to_string())
            };
            match opened {
                Ok(snap) => {
                    let _ = tx.send(chunk(
                        &id,
                        vec![json!({ "type": "snapshot", "snapshot": snap })],
                    ));
                    let thread_id = payload
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let terminal_id = payload
                        .get("terminalId")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_string();
                    let tx2 = tx.clone();
                    let id2 = id.clone();
                    let handle = tokio::spawn(async move {
                        loop {
                            match events.recv().await {
                                Ok(item) => {
                                    let same = item.get("threadId").and_then(Value::as_str)
                                        == Some(thread_id.as_str())
                                        && item.get("terminalId").and_then(Value::as_str)
                                            == Some(terminal_id.as_str());
                                    if same
                                        && item.get("type").and_then(Value::as_str)
                                            != Some("started")
                                        && tx2.send(chunk(&id2, vec![item])).is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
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
        method if crate::review::is_method(method) => {
            match crate::review::handle(state, method, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        method
            if crate::pull_requests::is_stream(method)
                && method == "pullRequests.subscribeRefreshes" =>
        {
            let scoped = payload.get("scoped").and_then(Value::as_bool) == Some(true);
            let first = if scoped {
                json!({ "revision": 0, "streamId": state.environment_id })
            } else {
                json!(0)
            };
            let _ = tx.send(chunk(&id, vec![first]));
            let mut refresh = state.pull_request_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match refresh.recv().await {
                        Ok(event) => {
                            let value = if scoped {
                                event
                            } else {
                                event.get("revision").cloned().unwrap_or(json!(0))
                            };
                            if tx2.send(chunk(&id2, vec![value])).is_err() {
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
        "pullRequests.subscribeLinkedThreadRefreshes" => {
            let _ = tx.send(chunk(&id, vec![json!(0)]));
            let mut refresh = state.linked_thread_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match refresh.recv().await {
                        Ok(event) => {
                            if tx2.send(chunk(&id2, vec![event])).is_err() {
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
        "homeWidgets.subscribe" => {
            let mut changes = state.home_widgets.subscribe();
            let state = state.clone();
            let tx = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match crate::home_widgets::list(&state) {
                        Ok(list) => {
                            if tx.send(chunk(&id2, vec![list])).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(failure(&id2, err));
                            break;
                        }
                    }
                    if changes.changed().await.is_err() {
                        break;
                    }
                }
            });
            streams.insert(id, handle);
            return;
        }
        "homeWidgets.delete" => {
            if payload["id"]
                .as_str()
                .map(str::trim)
                .unwrap_or_default()
                .is_empty()
            {
                let _ = tx.send(defect(&id, "Missing key\n  at [\"id\"]".to_owned()));
            } else {
                match crate::home_widgets::delete(state, &payload) {
                    Ok(v) => {
                        let _ = tx.send(success(&id, v));
                    }
                    Err(e) => {
                        let _ = tx.send(failure(&id, e));
                    }
                }
            }
        }
        "homeWidgets.applyEdits" => match crate::home_widgets::apply_edits(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(crate::home_widgets::ApplyError::Defect(msg)) => {
                let _ = tx.send(defect(&id, msg));
            }
            Err(crate::home_widgets::ApplyError::Failure(e)) => {
                let _ = tx.send(failure(&id, e));
            }
        },
        "memories.list" => match crate::memories::list(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "memories.create" => match crate::memories::create(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "memories.update" => match crate::memories::update(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "memories.delete" => match crate::memories::delete(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "chatProjects.list" => match crate::chat_projects::list(state) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "chatProjects.create" => match crate::chat_projects::create(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "chatProjects.update" => match crate::chat_projects::update(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "chatProjects.delete" => match crate::chat_projects::delete(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "secrets.storePasted" => {
            let thread_id = payload["threadId"].as_str().unwrap_or_default().trim();
            let value = payload["value"].as_str().unwrap_or_default().trim();
            if thread_id.is_empty() || value.is_empty() || value.encode_utf16().count() > 4096 {
                let _ = tx.send(defect(
                    &id,
                    "Expected non-blank threadId and value (max 4096 chars)".to_owned(),
                ));
            } else {
                match crate::secrets::store_pasted(state, &payload) {
                    Ok(v) => {
                        let _ = tx.send(success(&id, v));
                    }
                    Err(e) => {
                        let _ = tx.send(failure(&id, e));
                    }
                }
            }
        }
        "sourceControl.publishHost" => {
            let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
            let provider = payload["provider"].as_str().unwrap_or_default().trim();
            if cwd.is_empty() || provider.is_empty() {
                let _ = tx.send(defect(
                    &id,
                    "Expected non-blank cwd and provider".to_owned(),
                ));
            } else {
                let v = crate::source_control::publish_host(&payload);
                let _ = tx.send(success(&id, v));
            }
        }
        "issues.summaries" => match crate::issues::validate_summary_keys(&payload) {
            Ok(_) => {
                let _ = tx.send(failure(
                    &id,
                    json!({ "_tag": "IssueUnavailableError", "reason": "tracker-unsupported" }),
                ));
            }
            Err(msg) => {
                let _ = tx.send(defect(&id, msg));
            }
        },
        "pullRequests.artifacts" => {
            let _ = tx.send(failure(
                &id,
                json!({ "_tag": "PullRequestUnavailableError", "reason": "provider-unsupported" }),
            ));
        }
        method if crate::pull_requests::is_method(method) => {
            let result = if method == "pullRequests.generateReviewGuide" {
                crate::pull_requests::generate_review_guide_rpc(state, &payload)
            } else {
                crate::pull_requests::handle(state, method, &payload)
            };
            match result {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        method if crate::issues::is_method(method) => {
            if let Some(result) = crate::issues::handle_tracker(state, method, &payload) {
                let _ = tx.send(match result {
                    Ok(v) => success(&id, v),
                    Err(e) => failure(&id, e.to_json()),
                });
                return;
            }
            match crate::issues::handle(state, method, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        "assets.createUrl" => match crate::assets::create_url(state, &payload) {
            Ok(v) => {
                let _ = tx.send(success(&id, v));
            }
            Err(e) => {
                let _ = tx.send(defect(&id, e));
            }
        },
        method if crate::workspace_files::handles(method) => {
            match crate::workspace_files::dispatch(state, method, &payload) {
                Ok(v) => {
                    let _ = tx.send(success(&id, v));
                }
                Err(e) => {
                    let _ = tx.send(defect(&id, e));
                }
            }
        }
        "orchestration.launchThread" | "orchestration.dispatchCommand" => {
            crate::orchestration::command_rpc(
                state,
                tx,
                id,
                payload,
                method == "orchestration.launchThread",
            );
        }
        "orchestration.getThreadProjection" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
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
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut changes = state.thread_changes.subscribe();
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
                    if payload
                        .get("requestCompletionMarker")
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        let _ = tx.send(chunk(&id, vec![json!({ "kind": "synchronized" })]));
                    }
                    let tx2 = tx.clone();
                    let id2 = id.clone();
                    let handle = tokio::spawn(async move {
                        loop {
                            match changes.recv().await {
                                Ok((tid, item)) => {
                                    if tid == thread_id
                                        && tx2.send(chunk(&id2, vec![item])).is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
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
        "orchestration.getArchivedShellSnapshot"
        | "orchestration.getThreadFamily"
        | "orchestration.getThreadTitles"
        | "orchestration.getThreadLinkMetadata"
        | "orchestration.getWorktreeThreadIds"
        | "orchestration.getOlderSettledThreads"
        | "orchestration.getTurnItem"
        | "orchestration.getNativeChildWork"
        | "orchestration.searchThread"
        | "orchestration.searchThreads"
        | "orchestration.getTurnDiff"
        | "orchestration.getFullThreadDiff" => {
            let _ = tx.send(
                match crate::orchestration::request(state, method, &payload) {
                    Ok(value) => success(&id, value),
                    Err(message) => failure(
                        &id,
                        crate::orchestration::query_error(method, &payload, message),
                    ),
                },
            );
        }
        "orchestration.getWorkflowScript" => {
            let _ = tx.send(match crate::orchestration_work::script(&payload) {
                Ok(value) => success(&id, value),
                Err(error) => failure(&id, error),
            });
        }
        "orchestration.stopWorkflow" => {
            crate::orchestration::stop_workflow_rpc(state, tx, id, payload);
        }
        "orchestration.subscribeCommandOutput" => {
            crate::orchestration_work::subscribe_command_output(state, tx, streams, id, payload);
        }
        "orchestration.forceStopThread" => {
            let (state, tx) = (state.clone(), tx.clone());
            let method = method.to_string();
            tokio::spawn(async move {
                let thread_id = payload
                    .get("threadId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let codex = state.db.thread_payload(thread_id).is_some_and(|thread| {
                    crate::codex_app_server::is_codex(
                        &state,
                        thread["providerInstanceId"].as_str().unwrap_or(""),
                    )
                });
                let result = if codex {
                    crate::codex_app_server::force_stop(&state, &payload).await
                } else {
                    crate::orchestration_runs::force_stop(&state, &payload)
                };
                let _ = tx.send(match result {
                    Ok(value) => success(&id, value),
                    Err(message) => failure(
                        &id,
                        crate::orchestration::query_error(&method, &payload, message),
                    ),
                });
            });
        }
        "orchestration.searchThreadStream" => {
            crate::orchestration_search::subscribe(state, tx, streams, id, payload);
        }
        other if crate::providers::handles_rpc(other) => {
            dispatch_provider_rpc(state, tx, streams, id, other, payload, owner);
        }
        other if crate::integrations::handles_rpc(other) => {
            crate::integrations::handle_rpc(state, tx, streams, id, other, payload);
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
    owner: &str,
) {
    let state = state.clone();
    let tx = tx.clone();
    let method = method.to_string();
    let owner = owner.to_string();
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
                Ok(
                    crate::providers::RpcOut::Stream(first)
                    | crate::providers::RpcOut::Value(first),
                ) => {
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
                                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
                                Err(_) => break,
                            }
                        }
                    } else if method2 == "provider.install.subscribe" {
                        let mut events = state.providers.manage.install_events.subscribe();
                        loop {
                            match events.recv().await {
                                Ok(event) => {
                                    if tx2.send(chunk(&id2, vec![event])).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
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
            Ok(
                crate::providers::RpcOut::Value(value) | crate::providers::RpcOut::Stream(value),
            ) => {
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
        || matches!(
            method,
            "server.updateServerWithProgress"
                | "server.getStorageCleanupReport"
                | "server.getDatabaseStorage"
                | "cloud.installRelayClient"
        )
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
        let cwd = cwd.ok_or_else(|| {
            format!("A current project is required to browse relative workspace path '{partial}'.")
        })?;
        Path::new(&expand_home(cwd)).join(partial)
    } else {
        PathBuf::from(expand_home(partial))
    };
    let ends_with_sep = partial.ends_with('/') || partial.ends_with('\\') || partial == "~";
    let (parent, prefix) = if ends_with_sep {
        (target.clone(), String::new())
    } else {
        (
            target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| target.clone()),
            target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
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
        "entries": entries.into_iter().map(|(name, full_path)| json!({ "name": name, "fullPath": full_path })).collect::<Vec<_>>(),
    }))
}
