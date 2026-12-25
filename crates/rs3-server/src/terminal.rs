//! Terminals for the Rust server, backed by a real PTY (ConPTY on Windows) via portable-pty (MIT).

use crate::auth::{iso, now_ms};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

const HISTORY_LIMIT: usize = 512 * 1024;
const MAX_TERMINAL_LABEL_LENGTH: usize = 128;

// A root with one of these names is still an interactive shell, e.g. after `.bashrc` runs `exec zsh`.
const INTERACTIVE_SHELL_NAMES: &[&str] = &[
    "bash", "zsh", "fish", "sh", "dash", "ksh", "mksh", "tcsh", "csh", "nu",
];

#[derive(Clone, Debug, Default)]
pub struct ProcessTableSnapshot {
    pub children_by_parent: HashMap<u32, Vec<u32>>,
    pub command_by_id: HashMap<u32, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubprocessInspectResult {
    pub has_running_subprocess: bool,
    pub child_command: Option<String>,
    pub process_ids: Vec<u32>,
}

pub struct Session {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub shell: Option<String>,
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
    pub stop_on_settle: bool,
    pub has_running_subprocess: bool,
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
        self.has_active_subprocess_with(
            thread_id,
            cfg!(windows),
            query_process_table,
            query_foreground_process_group,
        )
    }

    pub fn has_active_subprocess_with<F, G>(
        &self,
        thread_id: &str,
        is_windows: bool,
        inspect: F,
        foreground_group: G,
    ) -> bool
    where
        F: FnOnce() -> Option<ProcessTableSnapshot>,
        G: Fn(u32) -> Option<u32>,
    {
        let running: Vec<(Arc<Mutex<Session>>, u32, Option<String>, bool)> = {
            let map = self.sessions.lock().unwrap();
            map.values()
                .filter_map(|session| {
                    let s = session.lock().unwrap();
                    if s.thread_id == thread_id && s.status == "running" && !s.stop_on_settle {
                        s.pid.map(|pid| {
                            (
                                session.clone(),
                                pid,
                                s.shell.clone(),
                                s.has_running_subprocess,
                            )
                        })
                    } else {
                        None
                    }
                })
                .collect()
        };
        if running.is_empty() {
            return false;
        }
        let Some(table) = inspect() else {
            return running.iter().any(|(_, _, _, last_known)| *last_known);
        };
        let mut active = false;
        for (session, pid, shell, _) in running {
            let mut result =
                derive_subprocess_inspect_result(&table, pid, shell.as_deref(), is_windows, None);
            // Only shell-named childless children are ambiguous; read the foreground group for those alone.
            if !result.has_running_subprocess
                && !is_windows
                && table
                    .children_by_parent
                    .get(&pid)
                    .is_some_and(|children| !children.is_empty())
            {
                let group = foreground_group(pid);
                result = derive_subprocess_inspect_result(
                    &table,
                    pid,
                    shell.as_deref(),
                    is_windows,
                    Some(group),
                );
            }
            {
                let mut s = session.lock().unwrap();
                if s.status == "running" && s.pid == Some(pid) {
                    s.has_running_subprocess = result.has_running_subprocess;
                }
            }
            if result.has_running_subprocess {
                active = true;
            }
        }
        active
    }

    pub fn close_on_settle(&self, thread_id: &str) {
        let keys: Vec<(String, String)> = {
            let map = self.sessions.lock().unwrap();
            map.iter()
                .filter_map(|(k, session)| {
                    if k.0 == thread_id && session.lock().unwrap().stop_on_settle {
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut map = self.sessions.lock().unwrap();
        for k in keys {
            if let Some(session) = map.remove(&k) {
                let mut s = session.lock().unwrap();
                if let Some(mut killer) = s.killer.take() {
                    let _ = killer.kill();
                }
                s.writer = None;
                s.master = None;
                let _ = self
                    .events
                    .send(json!({ "type": "closed", "threadId": k.0, "terminalId": k.1 }));
                let _ = self
                    .metadata
                    .send(json!({ "type": "remove", "threadId": k.0, "terminalId": k.1 }));
            }
        }
    }
}

fn truncate_terminal_wire_label(value: &str) -> String {
    if value.chars().count() <= MAX_TERMINAL_LABEL_LENGTH {
        value.to_string()
    } else {
        value.chars().take(MAX_TERMINAL_LABEL_LENGTH).collect()
    }
}

fn normalize_child_command_name(raw: &str, is_windows: bool) -> Option<String> {
    let mut trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('(') && trimmed.ends_with(')'))
    {
        trimmed = trimmed[1..trimmed.len() - 1].trim();
    }
    // Process names and macOS `comm` paths can contain spaces ("Google Chrome").
    let base = if is_windows {
        trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim()
    } else {
        trimmed.rsplit('/').next().unwrap_or(trimmed).trim()
    };
    let without_exe =
        if is_windows && base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
            &base[..base.len() - 4]
        } else {
            base
        };
    (!without_exe.is_empty()).then(|| without_exe.to_string())
}

pub fn derive_subprocess_inspect_result(
    snapshot: &ProcessTableSnapshot,
    terminal_pid: u32,
    shell: Option<&str>,
    is_windows: bool,
    foreground_process_group: Option<Option<u32>>,
) -> SubprocessInspectResult {
    let command_name = |pid: u32| {
        snapshot
            .command_by_id
            .get(&pid)
            .and_then(|raw| normalize_child_command_name(raw, is_windows))
    };
    let shell_name = command_name(terminal_pid);
    // `exec <command>` replaces the shell, leaving the command itself as the root.
    let root_is_command = !is_windows
        && shell.is_some()
        && shell_name.as_deref().is_some_and(|name| {
            let expected = normalize_child_command_name(shell.unwrap_or_default(), is_windows);
            Some(name) != expected.as_deref()
                && !INTERACTIVE_SHELL_NAMES.contains(&name.strip_prefix('-').unwrap_or(name))
        });
    // Async prompt themes fork childless shell helpers that are not user commands;
    // a foreground job owns the terminal's process group, and an unknown one counts as foreground.
    // Windows never forks, so a shell-named child there is a nested shell.
    let child_pid = if root_is_command {
        Some(terminal_pid)
    } else {
        snapshot
            .children_by_parent
            .get(&terminal_pid)
            .and_then(|children| {
                children.iter().copied().find(|&pid| {
                    if pid == terminal_pid {
                        return false;
                    }
                    is_windows
                        || shell_name.is_none()
                        || command_name(pid) != shell_name
                        || snapshot
                            .children_by_parent
                            .get(&pid)
                            .is_some_and(|c| !c.is_empty())
                        || foreground_process_group.is_some_and(|group| group != Some(terminal_pid))
                })
            })
    };
    let Some(child_pid) = child_pid else {
        return SubprocessInspectResult {
            has_running_subprocess: false,
            child_command: None,
            process_ids: Vec::new(),
        };
    };
    let mut visited = HashSet::from([terminal_pid]);
    let mut process_ids = vec![terminal_pid];
    let mut pending = vec![terminal_pid];
    while let Some(parent_pid) = pending.pop() {
        if let Some(children) = snapshot.children_by_parent.get(&parent_pid) {
            for &pid in children {
                if visited.insert(pid) {
                    process_ids.push(pid);
                    pending.push(pid);
                }
            }
        }
    }
    let child_command = command_name(child_pid).map(|name| truncate_terminal_wire_label(&name));
    SubprocessInspectResult {
        has_running_subprocess: true,
        child_command,
        process_ids,
    }
}

fn parse_posix_process_table(stdout: &str) -> ProcessTableSnapshot {
    let mut snapshot = ProcessTableSnapshot::default();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let mut parts = trimmed.splitn(3, |c: char| c.is_ascii_whitespace());
        let Some(Ok(pid)) = parts.next().map(str::parse::<u32>) else {
            continue;
        };
        let rest = parts.next().unwrap_or("");
        let (ppid_str, comm) = if !rest.is_empty() {
            let tail = parts.next().unwrap_or("").trim();
            (rest, tail)
        } else {
            continue;
        };
        let Ok(ppid) = ppid_str.trim().parse::<u32>() else {
            continue;
        };
        snapshot.command_by_id.insert(pid, comm.to_string());
        snapshot
            .children_by_parent
            .entry(ppid)
            .or_default()
            .push(pid);
    }
    snapshot
}

fn parse_windows_process_table(stdout: &str) -> ProcessTableSnapshot {
    let mut snapshot = ProcessTableSnapshot::default();
    for line in stdout.lines() {
        let mut parts = line.splitn(3, '|');
        let (Some(Ok(pid)), Some(Ok(ppid)), Some(name)) = (
            parts.next().map(|s| s.trim().parse::<u32>()),
            parts.next().map(|s| s.trim().parse::<u32>()),
            parts.next().map(str::trim),
        ) else {
            continue;
        };
        snapshot.command_by_id.insert(pid, name.to_string());
        snapshot
            .children_by_parent
            .entry(ppid)
            .or_default()
            .push(pid);
    }
    snapshot
}

// Field 8 of /proc/<pid>/stat is the tty's foreground process group; comm (field 2) may hold spaces or parens.
fn parse_proc_stat_foreground_process_group(stat: &str) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
    (tpgid > 0).then_some(tpgid as u32)
}

fn parse_proc_stat_entry(stat: &str) -> Option<(u32, String)> {
    let (head, rest) = stat.rsplit_once(')')?;
    let comm = head.split_once('(')?.1.trim().to_string();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if state == "Z" {
        return None;
    }
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some((ppid, comm))
}

fn query_process_table() -> Option<ProcessTableSnapshot> {
    if cfg!(windows) {
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,Name -ErrorAction Stop | ForEach-Object { Write-Output \"$($_.ProcessId)|$($_.ParentProcessId)|$($_.Name)\" }",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let snapshot = parse_windows_process_table(&text);
        (!snapshot.command_by_id.is_empty()).then_some(snapshot)
    } else if cfg!(target_os = "linux") {
        let mut snapshot = ProcessTableSnapshot::default();
        let procs = std::fs::read_dir("/proc").ok()?;
        for p in procs.flatten() {
            let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(p.path().join("stat")) else {
                continue;
            };
            let Some((ppid, comm)) = parse_proc_stat_entry(&stat) else {
                continue;
            };
            snapshot.command_by_id.insert(pid, comm);
            snapshot
                .children_by_parent
                .entry(ppid)
                .or_default()
                .push(pid);
        }
        (!snapshot.command_by_id.is_empty()).then_some(snapshot)
    } else {
        let output = std::process::Command::new("ps")
            .args(["-eo", "pid=,ppid=,comm="])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let snapshot = parse_posix_process_table(&text);
        (!snapshot.command_by_id.is_empty()).then_some(snapshot)
    }
}

fn query_foreground_process_group(terminal_pid: u32) -> Option<u32> {
    if cfg!(windows) {
        None
    } else if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{terminal_pid}/stat")).ok()?;
        parse_proc_stat_foreground_process_group(&stat)
    } else {
        let output = std::process::Command::new("ps")
            .args(["-o", "tpgid=", "-p", &terminal_pid.to_string()])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let tpgid: i64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .ok()?;
        (tpgid > 0).then_some(tpgid as u32)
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
        "hasRunningSubprocess": s.has_running_subprocess,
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

fn shell_command() -> (CommandBuilder, String) {
    if cfg!(windows) {
        let shell = "powershell.exe".to_string();
        let mut c = CommandBuilder::new(&shell);
        c.args(["-NoLogo"]);
        (c, shell)
    } else {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
        let mut c = CommandBuilder::new(&shell);
        c.arg("-l");
        (c, shell)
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
        let mut s = existing.lock().unwrap();
        if s.status == "running" {
            if let Some(stop_on_settle) = payload.get("stopOnSettle").and_then(Value::as_bool) {
                s.stop_on_settle = stop_on_settle;
            }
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
    let (mut cmd, shell_program) = shell_command();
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
        shell: Some(shell_program),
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
        stop_on_settle: payload
            .get("stopOnSettle")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        has_running_subprocess: false,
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
            s.has_running_subprocess = false;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_session(
        thread_id: &str,
        terminal_id: &str,
        pid: Option<u32>,
        shell: Option<&str>,
        stop_on_settle: bool,
        has_running_subprocess: bool,
    ) -> Arc<Mutex<Session>> {
        Arc::new(Mutex::new(Session {
            thread_id: thread_id.into(),
            terminal_id: terminal_id.into(),
            cwd: ".".into(),
            worktree_path: None,
            shell: shell.map(str::to_owned),
            status: "running".into(),
            pid,
            history: String::new(),
            exit_code: None,
            label: "Terminal".into(),
            updated_at: now(),
            sequence: 0,
            generation: "g".into(),
            cols: 80,
            rows: 24,
            stop_on_settle,
            has_running_subprocess,
            writer: None,
            killer: None,
            master: None,
        }))
    }

    fn snapshot_from(parents: &[(u32, u32)], commands: &[(u32, &str)]) -> ProcessTableSnapshot {
        let mut snap = ProcessTableSnapshot::default();
        for &(pid, ppid) in parents {
            snap.children_by_parent.entry(ppid).or_default().push(pid);
        }
        for &(pid, cmd) in commands {
            snap.command_by_id.insert(pid, cmd.to_string());
        }
        snap
    }

    #[test]
    fn has_active_subprocess_ignores_stop_on_settle_and_idle_shells() {
        let t = Terminals::new();
        let stop = fake_session("t1", "stop", Some(100), Some("/bin/zsh"), true, true);
        let idle = fake_session("t1", "idle", Some(200), Some("/bin/zsh"), false, false);
        t.sessions
            .lock()
            .unwrap()
            .insert(("t1".into(), "stop".into()), stop);
        t.sessions
            .lock()
            .unwrap()
            .insert(("t1".into(), "idle".into()), idle.clone());

        let snap = snapshot_from(&[(101, 100)], &[(100, "zsh"), (101, "node"), (200, "zsh")]);
        assert!(!t.has_active_subprocess_with("t1", false, || Some(snap), |_| None));
        assert!(!idle.lock().unwrap().has_running_subprocess);
        assert_eq!(
            summary(&idle.lock().unwrap())["hasRunningSubprocess"],
            false
        );
    }

    #[test]
    fn has_active_subprocess_detects_child_and_falls_back_on_query_failure() {
        let t = Terminals::new();
        let s = fake_session("t1", "main", Some(200), Some("/bin/zsh"), false, false);
        t.sessions
            .lock()
            .unwrap()
            .insert(("t1".into(), "main".into()), s.clone());

        // Child running under shell PID 200.
        let snap = snapshot_from(&[(201, 200)], &[(200, "zsh"), (201, "node")]);
        assert!(t.has_active_subprocess_with("t1", false, || Some(snap), |_| Some(200)));
        assert!(s.lock().unwrap().has_running_subprocess);
        assert_eq!(summary(&s.lock().unwrap())["hasRunningSubprocess"], true);

        // Query failure falls back to last polled result (true).
        assert!(t.has_active_subprocess_with("t1", false, || None, |_| None));

        // Subsequent successful query with no child clears the flag.
        let empty = snapshot_from(&[(1, 0)], &[(1, "init"), (200, "zsh")]);
        assert!(!t.has_active_subprocess_with("t1", false, || Some(empty), |_| None));
        assert!(!s.lock().unwrap().has_running_subprocess);
        assert!(!t.has_active_subprocess_with("t1", false, || None, |_| None));
    }

    #[test]
    fn derive_subprocess_handles_posix_exec_prompt_helpers_and_windows_nested_shells() {
        // POSIX exec <command> replaces the shell root with a non-shell command.
        let exec_snap = snapshot_from(&[], &[(200, "/usr/bin/node")]);
        let res = derive_subprocess_inspect_result(&exec_snap, 200, Some("/bin/bash"), false, None);
        assert!(res.has_running_subprocess);
        assert_eq!(res.child_command.as_deref(), Some("node"));
        assert_eq!(res.process_ids, vec![200]);

        // POSIX `exec zsh` keeps an interactive shell name, so root is NOT a command.
        let exec_shell = snapshot_from(&[], &[(200, "-zsh")]);
        let res =
            derive_subprocess_inspect_result(&exec_shell, 200, Some("/bin/bash"), false, None);
        assert!(!res.has_running_subprocess);

        // POSIX childless shell-named helper (async prompt theme).
        let helper = snapshot_from(&[(201, 200)], &[(200, "zsh"), (201, "zsh")]);
        assert!(
            !derive_subprocess_inspect_result(&helper, 200, Some("/bin/zsh"), false, None)
                .has_running_subprocess
        );
        assert!(
            !derive_subprocess_inspect_result(
                &helper,
                200,
                Some("/bin/zsh"),
                false,
                Some(Some(200))
            )
            .has_running_subprocess
        );
        // Foreground job owns the terminal process group -> counts.
        let fg = derive_subprocess_inspect_result(
            &helper,
            200,
            Some("/bin/zsh"),
            false,
            Some(Some(201)),
        );
        assert!(fg.has_running_subprocess);
        assert_eq!(fg.child_command.as_deref(), Some("zsh"));
        // Unknown foreground group (`Some(None)`) counts as foreground.
        assert!(
            derive_subprocess_inspect_result(&helper, 200, Some("/bin/zsh"), false, Some(None))
                .has_running_subprocess
        );

        // POSIX shell-named child WITH its own child counts immediately.
        let nested_posix = snapshot_from(
            &[(201, 200), (202, 201)],
            &[(200, "zsh"), (201, "zsh"), (202, "git")],
        );
        let res =
            derive_subprocess_inspect_result(&nested_posix, 200, Some("/bin/zsh"), false, None);
        assert!(res.has_running_subprocess);
        assert_eq!(res.process_ids, vec![200, 201, 202]);

        // Windows shell-named child is a nested shell and counts.
        let nested_win = snapshot_from(
            &[(201, 200)],
            &[
                (200, "powershell.exe"),
                (201, "C:\\Windows\\powershell.exe"),
            ],
        );
        let res =
            derive_subprocess_inspect_result(&nested_win, 200, Some("powershell.exe"), true, None);
        assert!(res.has_running_subprocess);
        assert_eq!(res.child_command.as_deref(), Some("powershell"));
    }

    #[test]
    fn has_active_subprocess_queries_foreground_group_only_for_ambiguous_posix_child() {
        let t = Terminals::new();
        let s = fake_session("t1", "main", Some(200), Some("/bin/zsh"), false, false);
        t.sessions
            .lock()
            .unwrap()
            .insert(("t1".into(), "main".into()), s);

        let helper = snapshot_from(&[(201, 200)], &[(200, "zsh"), (201, "zsh")]);
        let called = std::cell::Cell::new(false);
        let active = t.has_active_subprocess_with(
            "t1",
            false,
            || Some(helper),
            |pid| {
                assert_eq!(pid, 200);
                called.set(true);
                Some(200)
            },
        );
        assert!(called.get());
        assert!(!active);
    }

    #[test]
    fn close_on_settle_only_closes_stop_on_settle_sessions_for_thread() {
        let t = Terminals::new();
        let mut events = t.events.subscribe();
        t.sessions.lock().unwrap().insert(
            ("t1".into(), "stop".into()),
            fake_session("t1", "stop", Some(100), None, true, false),
        );
        t.sessions.lock().unwrap().insert(
            ("t1".into(), "keep".into()),
            fake_session("t1", "keep", Some(101), None, false, false),
        );
        t.sessions.lock().unwrap().insert(
            ("t2".into(), "other".into()),
            fake_session("t2", "other", Some(102), None, true, false),
        );

        t.close_on_settle("t1");
        let keys: Vec<(String, String)> = t.sessions.lock().unwrap().keys().cloned().collect();
        assert!(!keys.contains(&("t1".into(), "stop".into())));
        assert!(keys.contains(&("t1".into(), "keep".into())));
        assert!(keys.contains(&("t2".into(), "other".into())));
        let evt = events.try_recv().unwrap();
        assert_eq!(evt["type"], "closed");
        assert_eq!(evt["terminalId"], "stop");
    }

    #[test]
    fn process_table_and_proc_stat_parsers_handle_spaces_and_parens() {
        let posix = "  100   1 /bin/zsh\n  200 100 Google Chrome Helper\n";
        let snap = parse_posix_process_table(posix);
        assert_eq!(
            snap.command_by_id.get(&200).map(String::as_str),
            Some("Google Chrome Helper")
        );
        assert_eq!(snap.children_by_parent.get(&100), Some(&vec![200]));

        let win = "100|1|powershell.exe\n200|100|node.exe\n";
        let wsnap = parse_windows_process_table(win);
        assert_eq!(
            wsnap.command_by_id.get(&200).map(String::as_str),
            Some("node.exe")
        );
        assert_eq!(wsnap.children_by_parent.get(&100), Some(&vec![200]));

        let stat = "1234 (my (weird) proc) S 100 1234 100 34816 5678 4194304 0 0 0 0";
        assert_eq!(
            parse_proc_stat_entry(stat),
            Some((100, "my (weird) proc".to_string()))
        );
        assert_eq!(parse_proc_stat_foreground_process_group(stat), Some(5678));

        let zombie = "1235 (dead) Z 100 1235 100 0 -1 0 0 0 0 0";
        assert_eq!(parse_proc_stat_entry(zombie), None);
        assert_eq!(parse_proc_stat_foreground_process_group(zombie), None);

        assert_eq!(
            truncate_terminal_wire_label(&"a".repeat(200)).len(),
            MAX_TERMINAL_LABEL_LENGTH
        );
    }
}
