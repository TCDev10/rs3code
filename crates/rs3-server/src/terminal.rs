//! Terminals for the Rust server, backed by a real PTY (ConPTY on Windows) via portable-pty (MIT).

use crate::auth::{iso, now_ms};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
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
    pub cols: u16,
    pub rows: u16,
    writer: Option<mpsc::UnboundedSender<Vec<u8>>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    master: Option<Box<dyn MasterPty + Send>>,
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

    pub fn has_active_subprocess(&self, thread_id: &str) -> bool {
        let map = self.sessions.lock().unwrap();
        map.values().any(|session| {
            let s = session.lock().unwrap();
            s.thread_id == thread_id && s.status == "running"
        })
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
        "cols": s.cols,
        "rows": s.rows,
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
        payload
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        payload
            .get("terminalId")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string(),
    )
}

pub fn get(t: &Terminals, payload: &Value) -> Option<Arc<Mutex<Session>>> {
    t.sessions.lock().unwrap().get(&key(payload)).cloned()
}

fn shell_command() -> CommandBuilder {
    if cfg!(windows) {
        let mut c = CommandBuilder::new("powershell.exe");
        c.args(["-NoLogo"]);
        c
    } else {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
        let mut c = CommandBuilder::new(shell);
        c.arg("-l");
        c
    }
}

fn dim(payload: &Value, name: &str, default: u16) -> u16 {
    payload
        .get(name)
        .and_then(Value::as_u64)
        .map(|v| v.clamp(2, 1000) as u16)
        .unwrap_or(default)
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
    let cols = dim(payload, "cols", 80);
    let rows = dim(payload, "rows", 24);

    let pty = native_pty_system();
    let pair = pty
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("cannot open pty: {e}"))?;
    let mut cmd = shell_command();
    cmd.cwd(&cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    if let Some(env) = payload.get("env").and_then(Value::as_object) {
        for (k, v) in env {
            if let Some(v) = v.as_str() {
                cmd.env(k, v);
            }
        }
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("cannot start shell: {e}"))?;
    drop(pair.slave);
    let pid = child.process_id();
    let killer = child.clone_killer();
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("pty reader: {e}"))?;
    let mut writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("pty writer: {e}"))?;
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let session = Arc::new(Mutex::new(Session {
        thread_id: thread_id.clone(),
        terminal_id: terminal_id.clone(),
        cwd: cwd.clone(),
        worktree_path: payload
            .get("worktreePath")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: "running".into(),
        pid,
        history: String::new(),
        exit_code: None,
        label: "Terminal".into(),
        updated_at: now(),
        sequence: 0,
        generation: uuid::Uuid::new_v4().to_string(),
        cols,
        rows,
        writer: Some(in_tx),
        killer: Some(killer),
        master: Some(pair.master),
    }));
    t.sessions
        .lock()
        .unwrap()
        .insert((thread_id.clone(), terminal_id.clone()), session.clone());

    // Writer thread: PTY writes block, so keep them off the async runtime.
    std::thread::spawn(move || {
        while let Some(bytes) = in_rx.blocking_recv() {
            if writer.write_all(&bytes).is_err() {
                break;
            }
            let _ = writer.flush();
        }
    });

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    // Hold back an incomplete UTF-8 sequence at the end of the chunk.
                    let valid = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(e) => e.valid_up_to(),
                    };
                    if valid > 0 {
                        let text = String::from_utf8_lossy(&pending[..valid])
                            .into_owned()
                            .into_bytes();
                        pending.drain(..valid);
                        if out_tx.send(text).is_err() {
                            break;
                        }
                    }
                    if pending.len() > 4 {
                        let text = String::from_utf8_lossy(&pending).into_owned().into_bytes();
                        pending.clear();
                        if out_tx.send(text).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let t2 = t.clone();
    let sess = session.clone();
    tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let seq = {
                let mut s = sess.lock().unwrap();
                s.history.push_str(&text);
                if s.history.len() > HISTORY_LIMIT {
                    let cut = s.history.len() - HISTORY_LIMIT;
                    let cut = (cut..s.history.len())
                        .find(|i| s.history.is_char_boundary(*i))
                        .unwrap_or(0);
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
        let code =
            tokio::task::spawn_blocking(move || child.wait().ok().map(|st| st.exit_code() as i64))
                .await
                .ok()
                .flatten();
        let seq = {
            let mut s = sess.lock().unwrap();
            if s.status == "running" {
                s.status = "exited".into();
            }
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
        let _ = t2
            .metadata
            .send(json!({ "type": "upsert", "terminal": sum }));
    });

    let snap = snapshot(&session.lock().unwrap());
    let _ = t.events.send(json!({
        "type": "started", "threadId": snap["threadId"], "terminalId": snap["terminalId"], "snapshot": snap,
    }));
    let sum = summary(&session.lock().unwrap());
    let _ = t
        .metadata
        .send(json!({ "type": "upsert", "terminal": sum }));
    Ok(snap)
}

pub fn write(t: &Terminals, payload: &Value) -> Result<(), String> {
    let Some(session) = get(t, payload) else {
        return Err("terminal not found".into());
    };
    let data = payload.get("data").and_then(Value::as_str).unwrap_or("");
    let s = session.lock().unwrap();
    if let Some(tx) = s.writer.as_ref() {
        let _ = tx.send(data.as_bytes().to_vec());
    }
    Ok(())
}

pub fn resize(t: &Terminals, payload: &Value) {
    if let Some(session) = get(t, payload) {
        let mut s = session.lock().unwrap();
        let cols = dim(payload, "cols", s.cols);
        let rows = dim(payload, "rows", s.rows);
        s.cols = cols;
        s.rows = rows;
        if let Some(master) = s.master.as_ref() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }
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
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let terminal_id = payload
        .get("terminalId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut map = t.sessions.lock().unwrap();
    let keys: Vec<(String, String)> = map
        .keys()
        .filter(|(th, te)| {
            *th == thread_id && terminal_id.as_ref().map(|id| id == te).unwrap_or(true)
        })
        .cloned()
        .collect();
    for k in keys {
        if let Some(session) = map.remove(&k) {
            let mut s = session.lock().unwrap();
            if let Some(mut killer) = s.killer.take() {
                let _ = killer.kill();
            }
            s.writer = None;
            s.master = None;
            let _ = t
                .events
                .send(json!({ "type": "closed", "threadId": k.0, "terminalId": k.1 }));
            let _ = t
                .metadata
                .send(json!({ "type": "remove", "threadId": k.0, "terminalId": k.1 }));
        }
    }
}
