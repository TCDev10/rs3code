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

pub async fn handle_socket(state: Arc<AppState>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();

    let writer = tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            match out {
                Out::Text(text) => {
                    if let Ok(dir) = std::env::var("T3CODE_HOME") {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("rs3-ws-debug.log")) {
                            let _ = writeln!(f, "{text}");
                        }
                    }
                    eprintln!("[rs3-server] ws send {}", text.chars().take(400).collect::<String>());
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
        if let Ok(dir) = std::env::var("T3CODE_HOME") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("rs3-ws-debug.log")) {
                let _ = writeln!(f, "RECV {text}");
            }
        }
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
                    handle_request(&state, &tx, &mut streams, id, &method, payload);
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
) {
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

fn is_stream_method(method: &str) -> bool {
    method.starts_with("subscribe")
        || method.contains(".subscribe")
        || method.ends_with(".attach")
        || method.ends_with(".observe")
}
