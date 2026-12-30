use crate::db::Database;
use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::oneshot;

const LABEL: &str = "Preparing workspace";

fn preparation_driver(conn: &Connection, run: &Value) -> String {
    let thread = run["threadId"].as_str().unwrap_or_default();
    let instance = run["providerInstanceId"].as_str().unwrap_or("codex");
    let stored: Option<String> = conn
        .query_row(
            "SELECT driver FROM orchestration_v2_projection_provider_threads WHERE thread_id=?1 AND provider_instance_id=?2 ORDER BY updated_at DESC LIMIT 1",
            params![thread, instance],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if let Some(driver) = stored.filter(|driver| !driver.is_empty()) {
        return driver;
    }
    match instance {
        "claude" => "claudeAgent".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn preparation_item_id(conn: &Connection, run: &Value) -> String {
    let run_id = run["id"].as_str().unwrap_or_default();
    let driver = preparation_driver(conn, run);
    format!(
        "turn-item:provider:{}:native-item:{}",
        crate::threads::encode_uri_component(&driver),
        crate::threads::encode_uri_component(&format!("workspace-preparation:{run_id}")),
    )
}

pub(crate) fn item(
    conn: &Connection,
    run: &Value,
    status: &str,
    phase: Option<&str>,
    time: &str,
    command: &str,
) -> Result<i64, String> {
    let run_id = required(run, "id")?;
    let thread = required(run, "threadId")?;
    let id = preparation_item_id(conn, run);
    let existing: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let mut row = if let Some(raw) = &existing {
        serde_json::from_str(raw).map_err(|error| error.to_string())?
    } else {
        json!({"id":id,"threadId":thread,"runId":run_id,"nodeId":run["rootNodeId"],
            "ordinal":Database::next_turn_ordinal(conn,thread),"type":"command_execution","input":LABEL,
            "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"startedAt":time})
    };
    row["title"] = json!(match phase {
        Some("worktree") => "Preparing worktree",
        Some("setup") => "Starting setup script",
        _ => LABEL,
    });
    row["status"] = json!(status);
    row["updatedAt"] = json!(time);
    row["completedAt"] = json!((status != "running").then_some(time));
    if existing.is_some() {
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE turn_item_id=?1",
            params![id,status,time,row.to_string()],
        ).map_err(|error| error.to_string())?;
    } else {
        crate::orchestration_runtime::add_item(conn, &row)?;
    }
    Database::append_thread_event(conn, thread, "turn-item.updated", command, time, &row)
        .map_err(|error| error.to_string())
}

pub(crate) fn failure_item(
    conn: &Connection,
    run: &Value,
    failure: Option<&Value>,
    now: &str,
    command: &str,
) -> Result<(), String> {
    let run_id = required(run, "id")?;
    let thread = required(run, "threadId")?;
    let id = format!("turn-item:rs3:prepare-error:{run_id}");
    let sql = |error: rusqlite::Error| error.to_string();
    let raw: Option<String> = conn.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
        params![thread,id], |row| row.get(0),
    ).optional().map_err(sql)?;
    let mut row: Value = match raw.as_deref() {
        Some(raw) => serde_json::from_str(raw).map_err(|error| error.to_string())?,
        None if failure.is_none() => return Ok(()),
        None => json!({"id":id,"threadId":thread,"runId":run_id,"nodeId":run["rootNodeId"],
            "ordinal":Database::next_turn_ordinal(conn,thread),"type":"error","title":"Workspace preparation failed",
            "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"startedAt":now}),
    };
    if let Some(failure) = failure {
        row["failure"] = failure.clone();
    }
    row["status"] = json!(if failure.is_some() {
        "failed"
    } else {
        "cancelled"
    });
    row["completedAt"] = json!(now);
    row["updatedAt"] = json!(now);
    if raw.is_some() {
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status=?3,updated_at=?4,payload_json=?5
                WHERE thread_id=?1 AND turn_item_id=?2",
            params![thread,id,row["status"].as_str(),now,row.to_string()],
        ).map_err(sql)?;
    } else {
        crate::orchestration_runtime::add_item(conn, &row)?;
    }
    Database::append_thread_event(conn, thread, "turn-item.updated", command, now, &row)
        .map_err(sql)?;
    Ok(())
}

fn script<'a>(settings: &'a Value, project: &'a Value) -> Option<&'a Value> {
    let id = project["id"].as_str()?;
    let project_scripts = &project["scripts"];
    let defaults = &settings["defaultProjectScripts"];
    let scripts = settings["projectSettingsOverrides"][id]
        .get("defaultProjectScripts")
        .or_else(|| {
            if settings["projectSettingsFolded"] == true {
                Some(defaults)
            } else {
                None
            }
        })
        .or_else(|| {
            settings["projectScriptOverrides"].get(id).map(|local| {
                if local.is_null() {
                    defaults
                } else {
                    local
                }
            })
        })
        .unwrap_or_else(|| {
            if project_scripts
                .as_array()
                .is_some_and(|scripts| !scripts.is_empty())
            {
                project_scripts
            } else {
                defaults
            }
        });
    scripts
        .as_array()?
        .iter()
        .find(|script| script["runOnWorktreeCreate"] == true)
}

fn record_workspace(
    state: &AppState,
    thread: &str,
    run: &str,
    ticket: &str,
    workspace: &crate::orchestration_workspace::Workspace,
) -> Result<(), String> {
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let changed = tx.execute(
        "UPDATE orchestration_v2_projection_runs
          SET payload_json=json_set(payload_json,'$.rs3PreparationStage',
            CASE WHEN json_extract(payload_json,'$.rs3PreparationStage')='ready' THEN 'ready' ELSE 'workspace' END)
          WHERE thread_id=?1 AND run_id=?2 AND status='preparing'
            AND COALESCE(json_extract(payload_json,'$.rs3PreparationAttempt'),run_id)=?3",
        params![thread,run,ticket],
    ).map_err(|error|error.to_string())?;
    if changed == 0 {
        return Err("Workspace preparation ended".into());
    }
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET
          payload_json=json_set(payload_json,'$.branch',json(?2),'$.worktreePath',json(?3),'$.rs3TrackedWorktrees',json(?4))
          WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
        params![thread,workspace.branch.to_string(),workspace.path.to_string(),json!(workspace.tracked).to_string()],
    ).map_err(|error|error.to_string()).and_then(|changed|
        if changed == 1 { Ok(()) } else { Err("Thread is unavailable".into()) })?;
    tx.commit().map_err(|error| error.to_string())
}

fn stage(
    state: &AppState,
    thread: &str,
    run: &str,
    ticket: &str,
    stage: &str,
) -> Result<(), String> {
    let conn = state.db.conn.lock().unwrap();
    let changed = conn.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.rs3PreparationStage',?4)
          WHERE thread_id=?1 AND run_id=?2 AND status='preparing'
            AND COALESCE(json_extract(payload_json,'$.rs3PreparationAttempt'),run_id)=?3",
        params![thread,run,ticket,stage],
    ).map_err(|error|error.to_string())?;
    if changed == 1 {
        Ok(())
    } else {
        Err("Workspace preparation ended".into())
    }
}

fn mark_launch_checkout(state: &AppState, thread: &str, path: &Value) {
    crate::git_worktrees::track_launch_stage(state, thread, "checkout", "done", None);
    let has_submodules = path
        .as_str()
        .is_some_and(|path| std::path::Path::new(path).join(".gitmodules").is_file());
    if has_submodules {
        crate::git_worktrees::track_launch_stage(state, thread, "submodules", "done", None);
    } else {
        crate::git_worktrees::track_launch_stage(
            state,
            thread,
            "submodules",
            "skipped",
            Some("none"),
        );
    }
}

fn setup_shell_kind() -> &'static str {
    if cfg!(windows) {
        return "powershell";
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    let lowered = shell
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&shell)
        .to_ascii_lowercase();
    let name = lowered.strip_suffix(".exe").unwrap_or(&lowered);
    match name {
        "cmd" => "cmd",
        "fish" => "fish",
        "nu" => "nushell",
        "pwsh" | "powershell" => "powershell",
        _ => "posix",
    }
}

fn encode_posix_script(text: &str) -> String {
    let mut encoded = String::new();
    for character in text.chars() {
        let code = character as u32;
        if character == '\'' {
            encoded.push_str("'\\''");
        } else if character == '\\' || code <= 0x1f || code == 0x7f {
            encoded.push_str(&format!("\\0{code:03o}"));
        } else {
            encoded.push(character);
        }
    }
    encoded
}

fn wrap_setup_command(command: &str, kind: &str, sentinel: &str) -> String {
    let body = command.replace("\r\n", "\n").replace('\n', "\r");
    match kind {
        "powershell" => format!(
            "$global:LASTEXITCODE = $null; & {{\r{body}\r}}; if ($null -ne $LASTEXITCODE) {{ $__t3c = $LASTEXITCODE }} elseif ($?) {{ $__t3c = 0 }} else {{ $__t3c = 1 }}; Write-Host \"{sentinel}$__t3c\""
        ),
        "fish" => format!("begin\r{body}\rend; printf '\\n{sentinel}%s\\n' $status"),
        _ => {
            let normalized = command.replace("\r\n", "\n");
            let evaluate = |payload: &str| {
                format!(
                    "( __t3_command=$(printf '%b_' {payload}); eval \"${{__t3_command%_}}\" ); printf '\\n{sentinel}%s\\n' \"$?\""
                )
            };
            let inline = evaluate(&format!("'{}'", encode_posix_script(&normalized)));
            if format!(" {inline}\r").len() <= 1_023 {
                return inline;
            }
            let max_chunk = 1_023usize.saturating_sub(" __t3_command=\"$__t3_command\"''\r".len());
            let mut lines = Vec::new();
            let mut prefix = "__t3_command=";
            let mut chunk = String::new();
            let mut chunk_bytes = 0usize;
            for character in normalized.chars() {
                let encoded = encode_posix_script(&character.to_string());
                let bytes = encoded.len();
                if chunk_bytes + bytes > max_chunk {
                    lines.push(format!("{prefix}'{chunk}'"));
                    prefix = "__t3_command=\"$__t3_command\"";
                    chunk.clear();
                    chunk_bytes = 0;
                }
                chunk.push_str(&encoded);
                chunk_bytes += bytes;
            }
            lines.push(format!("{prefix}'{chunk}'"));
            lines.push(format!("{}; unset __t3_command", evaluate("\"$__t3_command\"")));
            lines.join("\r ")
        }
    }
}

fn sentinel_exit(line: &str, sentinel: &str) -> Option<i64> {
    let index = line.find(sentinel)?;
    let rest = &line[index + sentinel.len()..];
    let mut digits = String::new();
    for (i, ch) in rest.chars().enumerate() {
        if i == 0 && ch == '-' {
            digits.push(ch);
            continue;
        }
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            break;
        }
    }
    if digits.is_empty() || digits == "-" {
        None
    } else {
        digits.parse().ok()
    }
}

fn strip_terminal_controls(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            if ch != '\u{7}' {
                out.push(ch);
            }
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\u{5c}') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Runs the worktree setup script in the thread terminal, like ProjectSetupScriptRunner.

/// Whether the project's setup script may run, as the TS launch preparation decides.
/// A link paired below full access never runs it. An agent runs it only when the thread
/// that asked is in full access with the default interaction mode.
/// The administrator machine-wide policy, read from the path TypeScript uses on Windows.
/// A ceiling below full access means a recorded full-access thread is not in full access.
fn managed_runtime_ceiling_below_full_access() -> bool {
    let Ok(text) = std::fs::read_to_string(r"C:\Program Files\T3Code\policy.json") else {
        return false;
    };
    let Ok(policy) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    matches!(
        policy["limits"]["maxRuntimeMode"].as_str(),
        Some("approval-required" | "auto-accept-edits" | "auto")
    )
}

fn project_commands_permitted(state: &Arc<AppState>, snapshot: &Value, record: &Value) -> bool {
    let thread = &snapshot["thread"];
    let origin = &thread["linkOrigin"];
    if origin.is_object() && origin["access"] != "full-access" && origin["adopted"] != true {
        return false;
    }
    let message = list(snapshot, "messages")
        .iter()
        .find(|message| message["id"] == record["userMessageId"]);
    let asked_by = message
        .and_then(|message| message["createdBy"].as_str())
        .or_else(|| thread["createdBy"].as_str());
    if asked_by != Some("agent") {
        return true;
    }
    let asker_id = message
        .and_then(|message| message["senderThreadId"].as_str())
        .or_else(|| thread["id"].as_str());
    let asker = asker_id.and_then(|id| state.db.thread_payload(id));
    let Some(asker) = asker.filter(|asker| asker["deletedAt"].is_null()) else {
        return false;
    };
    asker["runtimeMode"] == "full-access"
        && asker["interactionMode"].as_str().unwrap_or("default") == "default"
        && !managed_runtime_ceiling_below_full_access()
}

async fn run_setup_in_terminal(
    state: &Arc<AppState>,
    thread: &str,
    project: &Value,
    path: &str,
    action: &Value,
    stop: &mut oneshot::Receiver<()>,
) -> Result<(), String> {
    let command = required(action, "command")?;
    let script_id = action.get("id").and_then(Value::as_str).unwrap_or("setup");
    let terminal_id = format!("setup-{script_id}");
    let kind = setup_shell_kind();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let sentinel = format!("__T3_SETUP_DONE__{token}:");
    let observed = kind != "cmd";
    let command_line = if observed {
        wrap_setup_command(command, kind, &sentinel)
    } else {
        command.to_owned()
    };
    let key = json!({"threadId": thread, "terminalId": terminal_id});
    crate::terminal::close(&state.terminals, &key);
    let mut events = state.terminals.events.subscribe();
    let project_root = required(project, "workspaceRoot")?;
    crate::terminal::open(
        &state.terminals,
        &json!({
            "threadId": thread,
            "terminalId": terminal_id,
            "cwd": path,
            "worktreePath": path,
            "env": {
                "T3CODE_PROJECT_ROOT": project_root,
                "T3CODE_WORKTREE_PATH": path,
                "COLORTERM": "",
                "T3CODE_TERMINAL_SHELL": "",
                "NO_COLOR": "1",
                "FORCE_COLOR": "0",
            },
        }),
    )
    .map_err(|_| "Could not start the project setup script".to_string())?;
    crate::git_worktrees::track_launch_script(
        state,
        thread,
        json!({
            "name": action.get("name").cloned().unwrap_or(Value::Null),
            "command": command,
            "terminalId": terminal_id,
        }),
    );
    crate::git_worktrees::track_launch_stage(state, thread, "setup-script", "running", None);
    // PowerShell and cmd have no line-editor signal, so TypeScript writes immediately.
    // Other shells wait until bracketed paste is on, or until 3 quiet seconds.
    if kind != "powershell" && kind != "cmd" {
        const PASTE_ON: &str = "\u{1b}[?2004h";
        const PASTE_OFF: &str = "\u{1b}[?2004l";
        let mut carry = String::new();
        let mut reading = false;
        let mut quiet_since = tokio::time::Instant::now();
        loop {
            let quiet_left =
                std::time::Duration::from_secs(3).saturating_sub(quiet_since.elapsed());
            tokio::select! {
                _ = &mut *stop => break,
                _ = tokio::time::sleep(quiet_left) => break,
                event = events.recv() => {
                    let Ok(event) = event else { continue; };
                    if event["threadId"] != thread || event["terminalId"] != terminal_id {
                        continue;
                    }
                    quiet_since = tokio::time::Instant::now();
                    match event["type"].as_str() {
                        Some("started") | Some("restarted") => {
                            reading = false;
                            carry.clear();
                        }
                        Some("output") => {
                            let text = format!("{carry}{}", event["data"].as_str().unwrap_or(""));
                            let on = text.rfind(PASTE_ON);
                            let off = text.rfind(PASTE_OFF);
                            if on != off {
                                reading = on > off;
                            }
                            let keep = PASTE_ON.len().saturating_sub(1);
                            let mut cut = text.len().saturating_sub(keep);
                            while cut < text.len() && !text.is_char_boundary(cut) {
                                cut += 1;
                            }
                            carry = text[cut..].to_owned();
                            if reading {
                                break;
                            }
                        }
                        Some("exited") | Some("closed") => break,
                        _ => {}
                    }
                }
            }
        }
    }
    let input = if kind == "posix" {
        format!(
            "\u{1b}[200~ {}\u{1b}[201~\r",
            command_line.replace('\r', "\n")
        )
    } else {
        format!(" {command_line}\r")
    };
    crate::terminal::write(
        &state.terminals,
        &json!({"threadId": thread, "terminalId": terminal_id, "data": input}),
    )?;
    let echoed: Vec<String> = command_line
        .split('\r')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let mut buffer = String::new();
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(200));
    let outcome = loop {
        tokio::select! {
            _ = &mut *stop => break Err("Workspace preparation was stopped".to_string()),
            _ = ticker.tick() => {
                if crate::git_worktrees::launch_setup_cancelled(state, thread) {
                    break Err("Workspace preparation was stopped".to_string());
                }
            }
            event = events.recv() => {
                let Ok(event) = event else { continue; };
                if event["threadId"] != thread || event["terminalId"] != terminal_id {
                    continue;
                }
                match event["type"].as_str() {
                    Some("output") => {
                        buffer.push_str(event["data"].as_str().unwrap_or(""));
                        let mut lines: Vec<String> = buffer
                            .split(|ch| ch == '\r' || ch == '\n')
                            .map(str::to_owned)
                            .collect();
                        buffer = lines.pop().unwrap_or_default();
                        if buffer.len() > 4_096 {
                            let cut = buffer.len() - 4_096;
                            let cut = (cut..buffer.len())
                                .find(|i| buffer.is_char_boundary(*i))
                                .unwrap_or(buffer.len());
                            buffer.drain(..cut);
                        }
                        let mut found = None;
                        for line in lines {
                            if observed {
                                if let Some(code) = sentinel_exit(&line, &sentinel) {
                                    found = Some(code);
                                    break;
                                }
                            }
                            let cleaned = strip_terminal_controls(&line);
                            let cleaned = cleaned.trim_end();
                            if cleaned.is_empty()
                                || cleaned.contains(&sentinel)
                                || echoed.iter().any(|echo| cleaned.ends_with(echo))
                            {
                                continue;
                            }
                            crate::git_worktrees::track_launch_tail(state, thread, cleaned);
                        }
                        if let Some(code) = found {
                            break if code == 0 {
                                Ok(())
                            } else {
                                Err(format!("Setup script exited with {code}."))
                            };
                        }
                    }
                    Some("exited") | Some("closed") => {
                        if !observed {
                            let code = event["exitCode"].as_i64();
                            break if code == Some(0) {
                                Ok(())
                            } else {
                                Err(format!(
                                    "Project setup script failed (exit code {})",
                                    code.unwrap_or(-1)
                                ))
                            };
                        }
                        break Err("Setup script exited with no exit code.".to_string());
                    }
                    _ => {}
                }
            }
        }
    };
    if outcome.as_ref().err().map(String::as_str) == Some("Workspace preparation was stopped") {
        crate::terminal::close(&state.terminals, &key);
    }
    let detail = match &outcome {
        Ok(()) => "exited with 0".to_string(),
        Err(message) => message.clone(),
    };
    crate::git_worktrees::track_launch_stage(
        state,
        thread,
        "setup-script",
        if outcome.is_ok() { "done" } else { "failed" },
        Some(&detail),
    );
    outcome
}

fn command(
    state: &Arc<AppState>,
    thread: &str,
    run: &str,
    ticket: &str,
    kind: &str,
    fields: Value,
) -> Result<i64, String> {
    let mut input = fields;
    input["type"] = json!(kind);
    input["commandId"] = json!(format!(
        "rs3:prepare:{ticket}:{kind}:{}",
        input["phase"].as_str().unwrap_or_default()
    ));
    input["threadId"] = json!(thread);
    input["runId"] = json!(run);
    input["rs3PreparationAttempt"] = json!(ticket);
    crate::orchestration_runs::command(state, &input)?
        .ok_or("Unknown workspace preparation command".into())
}

/// Sends a preparation command through the Codex app-server when the thread runs on Codex,
/// so a released run starts on the app-server session like a dispatched command.
async fn command_async(
    state: &Arc<AppState>,
    thread: &str,
    run: &str,
    ticket: &str,
    kind: &str,
    fields: Value,
) -> Result<i64, String> {
    let codex = state.db.thread_payload(thread).is_some_and(|thread| {
        crate::codex_app_server::is_codex(
            state,
            thread["providerInstanceId"].as_str().unwrap_or(""),
        )
    });
    if !codex {
        return command(state, thread, run, ticket, kind, fields);
    }
    let mut input = fields;
    input["type"] = json!(kind);
    input["commandId"] = json!(format!(
        "rs3:prepare:{ticket}:{kind}:{}",
        input["phase"].as_str().unwrap_or_default()
    ));
    input["threadId"] = json!(thread);
    input["runId"] = json!(run);
    input["rs3PreparationAttempt"] = json!(ticket);
    crate::codex_app_server::dispatch(state, &input).await
}

pub(crate) fn start(state: &Arc<AppState>, thread: &str, run: &str, ticket: &str) {
    let (sender, mut stop) = oneshot::channel();
    {
        let mut jobs = state.turns.preparations.lock().unwrap();
        if jobs.contains_key(run) {
            return;
        }
        jobs.insert(run.to_owned(), (ticket.to_owned(), sender));
    }
    let state = Arc::clone(state);
    let (thread, run, ticket) = (thread.to_owned(), run.to_owned(), ticket.to_owned());
    tokio::spawn(async move {
        let already_set_up = state.db.thread_projection(&thread).is_some_and(|snapshot| {
            list(&snapshot, "runs").iter().any(|row| {
                row["id"] == run
                    && row["status"] == "preparing"
                    && row["rs3PreparationStage"] == "ready"
            })
        });
        let strategy = state.db.thread_projection(&thread).and_then(|snapshot| {
            list(&snapshot, "runs")
                .iter()
                .find(|row| row["id"] == run)
                .map(|record| {
                    record
                        .get("workspacePreparation")
                        .unwrap_or(&record["rs3WorkspaceStrategy"])
                        .clone()
                })
        });
        if let Some(strategy) = &strategy {
            crate::git_worktrees::track_launch_setup(&state, &thread, strategy);
        }
        let worktree_setup = strategy
            .as_ref()
            .is_some_and(|strategy| strategy["type"] == "worktree");
        if worktree_setup {
            crate::git_worktrees::track_launch_stage(&state, &thread, "checkout", "running", None);
        }
        let progress = if already_set_up {
            Ok(0)
        } else {
            command_async(
                &state,
                &thread,
                &run,
                &ticket,
                "prepared-run.progress",
                json!({"phase":"worktree"}),
            )
            .await
        };
        let prepared = {
            let state = Arc::clone(&state);
            let (thread, run, ticket) = (thread.clone(), run.clone(), ticket.clone());
            tokio::task::spawn_blocking(move || {
                let snapshot = state
                    .db
                    .thread_projection(&thread)
                    .ok_or("Thread is unavailable")?;
                let record = list(&snapshot, "runs")
                    .iter()
                    .find(|row| row["id"] == run && row["status"] == "preparing")
                    .ok_or("Run is no longer preparing")?;
                let project = state
                    .db
                    .project(required(&snapshot["thread"], "projectId")?)
                    .ok_or("Project not found")?;
                if record["rs3PreparationStage"] == "script" {
                    return Err(
                        "The previous server stopped while a setup script was running".to_owned(),
                    );
                }
                let already_set_up = record["rs3PreparationStage"] == "ready";
                let workspace = crate::orchestration_workspace::prepare(
                    &state,
                    &thread,
                    &project,
                    record
                        .get("workspacePreparation")
                        .unwrap_or(&record["rs3WorkspaceStrategy"]),
                )?;
                record_workspace(&state, &thread, &run, &ticket, &workspace)?;
                let action = (!already_set_up
                    && project_commands_permitted(&state, &snapshot, &record)
                    && workspace.path.is_string())
                .then(|| script(&state.settings.current(), &project).cloned())
                .flatten();
                let rename = snapshot["messages"]
                    .as_array()
                    .and_then(|messages| {
                        messages
                            .iter()
                            .find(|message| message["role"] == "user")
                            .cloned()
                    })
                    .map(|message| {
                        let strategy = record
                            .get("workspacePreparation")
                            .unwrap_or(&record["rs3WorkspaceStrategy"])
                            .clone();
                        (strategy, message)
                    });
                Ok::<_, String>((project, workspace.path, action, rename))
            })
            .await
            .unwrap_or_else(|_| Err("Workspace preparation could not finish".into()))
        };
        let prepared = prepared.and_then(|prepared| progress.map(|_| prepared));
        let mut background = None;
        let result = async {
            let (project, path, action, rename) = prepared?;
            if worktree_setup {
                mark_launch_checkout(&state, &thread, &path);
            }
            if let Some((strategy, message)) = rename {
                crate::threads::rename_temporary_worktree_branch(
                    &state, &thread, &ticket, &strategy, &message,
                )
                .await;
            }
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty))
                || crate::git_worktrees::launch_setup_cancelled(&state, &thread)
            {
                return Err("Workspace preparation was stopped".into());
            }
            if let Some(action) = action {
                command_async(
                    &state,
                    &thread,
                    &run,
                    &ticket,
                    "prepared-run.progress",
                    json!({"phase":"setup"}),
                )
                .await?;
                stage(&state, &thread, &run, &ticket, "script")?;
                let path = path
                    .as_str()
                    .ok_or("Workspace path is unavailable")?
                    .to_owned();
                if action["async"] == false {
                    run_setup_in_terminal(&state, &thread, &project, &path, &action, &mut stop)
                        .await?;
                } else {
                    background = Some((project.clone(), path, action.clone()));
                }
            }
            stage(&state, &thread, &run, &ticket, "ready")?;
            command_async(
                &state,
                &thread,
                &run,
                &ticket,
                "prepared-run.release",
                json!({}),
            )
            .await
        }
        .await;
        if worktree_setup {
            match &result {
                Ok(_) => {
                    let path = state
                        .db
                        .thread_payload(&thread)
                        .and_then(|thread| thread["worktreePath"].as_str().map(str::to_owned));
                    crate::git_worktrees::track_launch_stage(
                        &state, &thread, "agent", "done", None,
                    );
                    crate::git_worktrees::track_launch_finish(
                        &state,
                        &thread,
                        "done",
                        None,
                        path.as_deref(),
                    );
                }
                Err(message) => {
                    crate::git_worktrees::track_launch_finish(
                        &state,
                        &thread,
                        if message == "Workspace preparation was stopped" {
                            "cancelled"
                        } else {
                            "failed"
                        },
                        Some(message),
                        None,
                    );
                }
            }
        }
        if result.is_ok() {
            if let Some((project, path, action)) = background {
                if let Err(message) =
                    run_setup_in_terminal(&state, &thread, &project, &path, &action, &mut stop)
                        .await
                {
                    if message != "Workspace preparation was stopped" {
                        record_background_failure(&state, &thread, &run, &message);
                    }
                }
            }
        }
        {
            let mut jobs = state.turns.preparations.lock().unwrap();
            if jobs.get(&run).is_some_and(|(active, _)| active == &ticket) {
                jobs.remove(&run);
            }
        }
        if let Err(message) = result {
            let _ = command_async(
                &state,
                &thread,
                &run,
                &ticket,
                "prepared-run.fail",
                json!({"failure":{
                    "class":"unknown","code":"workspace_preparation_failed","message":message,"retryable":true,
                }}),
            ).await;
        }
    });
}

/// Prepares the workspace of a launch that carried no initial message, after the reply.
pub(crate) fn start_launch_workspace(
    state: &Arc<AppState>,
    thread: &str,
    strategy: &Value,
    holds_workspace: bool,
) {
    let state = Arc::clone(state);
    let thread = thread.to_owned();
    let strategy = strategy.clone();
    tokio::spawn(async move {
        let worktree_setup = strategy["type"] == "worktree";
        crate::git_worktrees::track_launch_setup(&state, &thread, &strategy);
        if worktree_setup {
            crate::git_worktrees::track_launch_stage(&state, &thread, "checkout", "running", None);
        }
        let work = {
            let state = Arc::clone(&state);
            let thread = thread.clone();
            let strategy = strategy.clone();
            tokio::task::spawn_blocking(move || {
                let snapshot = state
                    .db
                    .thread_projection(&thread)
                    .ok_or("Thread is unavailable")?;
                let project = state
                    .db
                    .project(required(&snapshot["thread"], "projectId")?)
                    .ok_or("Project not found")?;
                let workspace =
                    crate::orchestration_workspace::prepare(&state, &thread, &project, &strategy)?;
                {
                    let conn = state.db.conn.lock().unwrap();
                    conn.execute(
                        "UPDATE orchestration_v2_projection_threads SET
                          payload_json=json_set(payload_json,'$.branch',json(?2),'$.worktreePath',json(?3),'$.rs3TrackedWorktrees',json(?4))
                          WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
                        params![
                            thread,
                            workspace.branch.to_string(),
                            workspace.path.to_string(),
                            json!(workspace.tracked).to_string()
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                }
                let action = (project_commands_permitted(&state, &snapshot, &Value::Null)
                    && workspace.path.is_string())
                .then(|| script(&state.settings.current(), &project).cloned())
                .flatten();
                Ok::<_, String>((project, workspace.path, action))
            })
            .await
            .unwrap_or_else(|_| Err("Workspace preparation could not finish".into()))
        };
        let mut background = None;
        let result = async {
            let (project, path, action) = work?;
            if worktree_setup {
                mark_launch_checkout(&state, &thread, &path);
            }
            if crate::git_worktrees::launch_setup_cancelled(&state, &thread) {
                return Err("Workspace preparation was stopped".into());
            }
            if let Some(action) = action {
                let (_keep, mut stop) = oneshot::channel();
                let path = path
                    .as_str()
                    .ok_or("Workspace path is unavailable")?
                    .to_owned();
                if action["async"] == false {
                    run_setup_in_terminal(&state, &thread, &project, &path, &action, &mut stop)
                        .await?;
                } else {
                    background = Some((project.clone(), path, action.clone(), _keep, stop));
                }
            }
            Ok::<_, String>(())
        }
        .await;
        if worktree_setup {
            match &result {
                Ok(_) => {
                    let path = state
                        .db
                        .thread_payload(&thread)
                        .and_then(|thread| thread["worktreePath"].as_str().map(str::to_owned));
                    crate::git_worktrees::track_launch_stage(
                        &state, &thread, "agent", "done", None,
                    );
                    crate::git_worktrees::track_launch_finish(
                        &state,
                        &thread,
                        "done",
                        None,
                        path.as_deref(),
                    );
                }
                Err(message) => crate::git_worktrees::track_launch_finish(
                    &state,
                    &thread,
                    if message == "Workspace preparation was stopped" {
                        "cancelled"
                    } else {
                        "failed"
                    },
                    Some(message),
                    None,
                ),
            }
        }
        if holds_workspace {
            state
                .turns
                .release_workspace(&thread, result.as_ref().err().cloned());
        }
        crate::threads::publish_thread(&state, &thread);
        if let Some((project, path, action, _keep, mut stop)) = background {
            let _ =
                run_setup_in_terminal(&state, &thread, &project, &path, &action, &mut stop).await;
        }
    });
}

fn record_background_failure(state: &AppState, thread: &str, run: &str, message: &str) {
    let Some(projection) = state.db.thread_projection(thread) else {
        return;
    };
    let Some(run) = list(&projection, "runs")
        .iter()
        .find(|row| row["id"] == run)
    else {
        return;
    };
    let failure = json!({"class":"unknown","code":"workspace_preparation_failed","message":message,"retryable":false});
    let result = {
        let mut conn = state.db.conn.lock().unwrap();
        conn.transaction()
            .map_err(|error| error.to_string())
            .and_then(|tx| {
                failure_item(&tx, run, Some(&failure), &crate::threads::now(), "")?;
                let sequence = crate::orchestration_commands::sequence(&tx)
                    .map_err(|error| error.to_string())?;
                tx.commit().map_err(|error| error.to_string())?;
                Ok(sequence)
            })
    };
    if let Ok(sequence) = result {
        crate::threads::publish_shell(state, thread, sequence);
        crate::threads::publish_thread(state, thread);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_retires_the_failure_card_without_changing_its_position() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, run) = db
            .add_user_message(
                "t",
                "m",
                &json!({"text":"Start"}),
                "start",
                "preparing",
                now,
            )
            .unwrap();
        let project = db.thread_projection("t").unwrap();
        let record = &project["runs"][0];
        let id = format!("turn-item:rs3:prepare-error:{run}");
        let failure = json!({"class":"unknown","code":"workspace_preparation_failed","message":"setup failed","retryable":true});
        failure_item(
            &db.conn.lock().unwrap(),
            record,
            Some(&failure),
            now,
            "fail",
        )
        .unwrap();
        let first = db.turn_item("t", &id).unwrap().unwrap();
        assert_eq!(first["status"], "failed");
        failure_item(&db.conn.lock().unwrap(), record, None, now, "retry").unwrap();
        let second = db.turn_item("t", &id).unwrap().unwrap();
        assert_eq!(second["status"], "cancelled");
        assert_eq!(second["ordinal"], first["ordinal"]);
    }

    #[test]
    fn setup_script_respects_project_settings() {
        let project = json!({"id":"p","scripts":[{"id":"local","runOnWorktreeCreate":true}]});
        let settings = json!({"defaultProjectScripts":[{"id":"default","runOnWorktreeCreate":true}],
            "projectSettingsOverrides":{"p":{"defaultProjectScripts":[]}}});
        assert!(script(&settings, &project).is_none());
        assert_eq!(script(&json!({}), &project).unwrap()["id"], "local");
        let folded = json!({"projectSettingsFolded":true,
            "defaultProjectScripts":[{"id":"default","runOnWorktreeCreate":true}]});
        assert_eq!(script(&folded, &project).unwrap()["id"], "default");
    }
}
