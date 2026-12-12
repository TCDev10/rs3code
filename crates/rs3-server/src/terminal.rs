//! Terminals for the Rust server.
//!
//! Each terminal runs the user's shell with piped stdin/stdout/stderr (no PTY yet),
//! so full-screen programs are limited, but commands, output and history work.

use crate::auth::{iso, now_ms};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

const HISTORY_LIMIT: usize = 512 * 1024;

pub struct Session {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: String,
    pub pid: Option<u32>,
    pub history: String,
    pub exit_code: Option<i64>,
    pub label: String,
    pub updated_at: String,
    pub sequence: i64,
    pub generation: String,
    stdin: Option<mpsc::UnboundedSender<Vec<u8>>>,
    killer: Option<tokio::sync::oneshot::Sender<()>>,
}

pub struct Terminals {
    pub sessions: Mutex<HashMap<(String, String), Arc<Mutex<Session>>>>,
    pub events: broadcast::Sender<Value>,
    pub metadata: broadcast::Sender<Value>,
}

impl Terminals {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            events: broadcast::channel(1024).0,
            metadata: broadcast::channel(256).0,
        }
    }
}

fn now() -> String {
    iso(now_ms())
}

pub fn snapshot(s: &Session) -> Value {
    json!({
        "threadId": s.thread_id,
        "terminalId": s.terminal_id,
        "cwd": s.cwd,
        "worktreePath": s.worktree_path,
        "status": s.status,
        "pid": s.pid,
        "history": s.history,
        "exitCode": s.exit_code,
        "exitSignal": null,
        "label": s.label,
        "updatedAt": s.updated_at,
        "sequence": s.sequence,
        "sessionGeneration": s.generation,
    })
}

fn summary(s: &Session) -> Value {
    json!({
        "threadId": s.thread_id,
        "terminalId": s.terminal_id,
        "cwd": s.cwd,
        "worktreePath": s.worktree_path,
        "status": s.status,
        "pid": s.pid,
        "exitCode": s.exit_code,
        "exitSignal": null,
        "hasRunningSubprocess": s.status == "running",
        "label": s.label,
        "updatedAt": s.updated_at,
    })
}

pub fn metadata_snapshot(t: &Terminals) -> Value {
    let map = t.sessions.lock().unwrap();
    let list: Vec<Value> = map.values().map(|s| summary(&s.lock().unwrap())).collect();
    json!({ "type": "snapshot", "terminals": list })
}

fn key(payload: &Value) -> (String, String) {
    (
        payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string(),
        payload.get("terminalId").and_then(Value::as_str).unwrap_or("default").to_string(),
    )
}

pub fn get(t: &Terminals, payload: &Value) -> Option<Arc<Mutex<Session>>> {
    t.sessions.lock().unwrap().get(&key(payload)).cloned()
}

fn shell_command() -> tokio::process::Command {
    if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.args(["-NoLogo", "-NoProfile", "-NoExit"]);
        c
    } else {
        let mut c = tokio::process::Command::new(std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into()));
        c.arg("-i");
        c
    }
}

/// Opens (or reuses) a terminal and returns its snapshot.
pub fn open(t: &Arc<Terminals>, payload: &Value) -> Result<Value, String> {
    let (thread_id, terminal_id) = key(payload);
    if thread_id.is_empty() {
        return Err("threadId is required".into());
    }
    if let Some(existing) = get(t, payload) {
        let s = existing.lock().unwrap();
        if s.status == "running" {
            return Ok(snapshot(&s));
        }
    }
    let cwd = payload
        .get("worktreePath")
        .and_then(Value::as_str)
        .or_else(|| payload.get("cwd").and_then(Value::as_str))
        .unwrap_or(".")
        .to_string();
    let _ = std::fs::create_dir_all(&cwd);
    let mut cmd = shell_command();
    cmd.current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(env) = payload.get("env").and_then(Value::as_object) {
        for (k, v) in env {
            if let Some(v) = v.as_str() {
                cmd.env(k, v);
            }
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start shell: {e}"))?;
    let pid = child.id();
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();

    let session = Arc::new(Mutex::new(Session {
        thread_id: thread_id.clone(),
        terminal_id: terminal_id.clone(),
        cwd: cwd.clone(),
        worktree_path: payload.get("worktreePath").and_then(Value::as_str).map(str::to_owned),
        status: "running".into(),
        pid,
        history: String::new(),
        exit_code: None,
        label: "Terminal".into(),
        updated_at: now(),
        sequence: 0,
        generation: uuid::Uuid::new_v4().to_string(),
        stdin: Some(in_tx),
        killer: Some(kill_tx),
    }));
    t.sessions
        .lock()
        .unwrap()
        .insert((thread_id.clone(), terminal_id.clone()), session.clone());

    tokio::spawn(async move {
        while let Some(bytes) = in_rx.recv().await {
            if let Some(w) = stdin.as_mut() {
                if w.write_all(&bytes).await.is_err() {
                    break;
                }
                let _ = w.flush().await;
            }
        }
    });

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    for reader in [stdout.map(|r| Box::new(r) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), stderr.map(|r| Box::new(r) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)]
        .into_iter()
        .flatten()
    {
        let tx = out_tx.clone();
        tokio::spawn(async move {
            let mut reader = reader;
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    drop(out_tx);

    let t2 = t.clone();
    let sess = session.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                chunk = out_rx.recv() => {
                    match chunk {
                        Some(bytes) => {
                            let text = String::from_utf8_lossy(&bytes).into_owned();
                            let seq = {
                                let mut s = sess.lock().unwrap();
                                s.history.push_str(&text);
                                if s.history.len() > HISTORY_LIMIT {
                                    let cut = s.history.len() - HISTORY_LIMIT;
                                    let cut = (cut..s.history.len()).find(|i| s.history.is_char_boundary(*i)).unwrap_or(0);
                                    s.history.drain(..cut);
                                }
                                s.sequence += 1;
                                s.updated_at = now();
                                s.sequence
                            };
                            let _ = t2.events.send(json!({
                                "type": "output", "threadId": thread_id, "terminalId": terminal_id,
                                "sequence": seq, "data": text,
                            }));
                        }
                        None => break,
                    }
                }
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    break;
                }
            }
        }
        let code = child.wait().await.ok().and_then(|st| st.code()).map(|c| c as i64);
        let seq = {
            let mut s = sess.lock().unwrap();
            s.status = "exited".into();
            s.exit_code = code;
            s.pid = None;
            s.sequence += 1;
            s.updated_at = now();
            s.sequence
        };
        let _ = t2.events.send(json!({
            "type": "exited", "threadId": thread_id, "terminalId": terminal_id,
            "sequence": seq, "exitCode": code, "exitSignal": null,
        }));
        let sum = summary(&sess.lock().unwrap());
        let _ = t2.metadata.send(json!({ "type": "upsert", "terminal": sum }));
    });

    let snap = snapshot(&session.lock().unwrap());
    let _ = t.events.send(json!({
        "type": "started", "threadId": snap["threadId"], "terminalId": snap["terminalId"], "snapshot": snap,
    }));
    let sum = summary(&session.lock().unwrap());
    let _ = t.metadata.send(json!({ "type": "upsert", "terminal": sum }));
    Ok(snap)
}

pub fn write(t: &Terminals, payload: &Value) -> Result<(), String> {
    let Some(session) = get(t, payload) else { return Err("terminal not found".into()) };
    let data = payload.get("data").and_then(Value::as_str).unwrap_or("");
    // Piped shells on Windows read lines; translate Enter to a newline.
    let data = if cfg!(windows) { data.replace('\r', "\n") } else { data.to_string() };
    let s = session.lock().unwrap();
    if let Some(tx) = s.stdin.as_ref() {
        let _ = tx.send(data.into_bytes());
    }
    Ok(())
}

pub fn clear(t: &Terminals, payload: &Value) {
    if let Some(session) = get(t, payload) {
        let (seq, snap) = {
            let mut s = session.lock().unwrap();
            s.history.clear();
            s.sequence += 1;
            s.generation = uuid::Uuid::new_v4().to_string();
            s.updated_at = now();
            (s.sequence, snapshot(&s))
        };
        let _ = t.events.send(json!({
            "type": "cleared", "threadId": snap["threadId"], "terminalId": snap["terminalId"], "sequence": seq,
        }));
    }
}

pub fn close(t: &Terminals, payload: &Value) {
    let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
    let terminal_id = payload.get("terminalId").and_then(Value::as_str).map(str::to_owned);
    let mut map = t.sessions.lock().unwrap();
    let keys: Vec<(String, String)> = map
        .keys()
        .filter(|(th, te)| *th == thread_id && terminal_id.as_ref().map(|id| id == te).unwrap_or(true))
        .cloned()
        .collect();
    for k in keys {
        if let Some(session) = map.remove(&k) {
            let mut s = session.lock().unwrap();
            if let Some(killer) = s.killer.take() {
                let _ = killer.send(());
            }
            s.stdin = None;
            let _ = t.events.send(json!({ "type": "closed", "threadId": k.0, "terminalId": k.1 }));
            let _ = t.metadata.send(json!({ "type": "remove", "threadId": k.0, "terminalId": k.1 }));
        }
    }
}
