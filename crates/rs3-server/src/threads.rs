//! Thread launch, messages and Codex sessions for the Rust server.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub fn now() -> String {
    iso(now_ms())
}

fn publish_shell(state: &AppState, thread_id: &str, sequence: i64) {
    if let Some(shell) = state.db.thread_shell(thread_id) {
        let archived = shell.get("archivedAt").map(|v| !v.is_null()).unwrap_or(false);
        let _ = state.shell_changes.send(json!({
            "kind": "thread.updated",
            "sequence": sequence,
            "location": if archived { "archive" } else { "active" },
            "thread": shell,
        }));
    }
}

fn publish_thread(state: &AppState, thread_id: &str) {
    if let Some(projection) = state.db.thread_projection(thread_id) {
        let sequence = state.db.max_sequence();
        let _ = state.thread_changes.send((
            thread_id.to_string(),
            json!({ "kind": "snapshot", "snapshotSequence": sequence, "projection": projection }),
        ));
    }
}

fn thread_cwd(state: &AppState, thread: &Value) -> String {
    if let Some(w) = thread.get("worktreePath").and_then(Value::as_str) {
        return w.to_string();
    }
    thread
        .get("projectId")
        .and_then(Value::as_str)
        .and_then(|p| state.db.project_root(p))
        .unwrap_or_else(|| state.t3_home.join("scratch").to_string_lossy().into_owned())
}

/// Handles orchestration.launchThread. Returns the RPC result.
pub fn launch_thread(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    let now = now();
    let command_id = input.get("commandId").and_then(Value::as_str).unwrap_or("").to_string();
    let thread_id = input
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let project_id = input.get("projectId").and_then(Value::as_str).ok_or("projectId is required")?;
    let existing = state.db.thread_payload(&thread_id);
    let mut sequence = state.db.max_sequence();
    if existing.is_none() {
        let model_selection = input
            .get("modelSelection")
            .cloned()
            .unwrap_or_else(|| json!({ "instanceId": "codex", "model": "gpt-6-luna" }));
        let provider = model_selection
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .to_string();
        let strategy = input.get("workspaceStrategy").cloned().unwrap_or(json!({ "type": "root" }));
        let worktree = strategy.get("worktreePath").and_then(Value::as_str).map(str::to_owned);
        let branch = strategy.get("branch").cloned().unwrap_or(Value::Null);
        let thread = json!({
            "createdBy": "user",
            "creationSource": input.get("creationSource").cloned().unwrap_or(json!("web")),
            "id": thread_id,
            "projectId": project_id,
            "title": input.get("title").and_then(Value::as_str).unwrap_or("New thread"),
            "providerInstanceId": provider,
            "modelSelection": model_selection,
            "runtimeMode": input.get("runtimeMode").cloned().unwrap_or(json!("full-access")),
            "interactionMode": input.get("interactionMode").cloned().unwrap_or(json!("default")),
            "branch": branch,
            "worktreePath": worktree,
            "activeProviderThreadId": null,
            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
            "archivedAt": null,
            "settledOverride": null,
            "settledAt": null,
            "lastVisitedAt": null,
            "deletedAt": null,
        });
        sequence = state.db.create_thread(&thread, &command_id, &now)?;
    }
    if let Some(message) = input.get("initialMessage") {
        let text = message.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let message_id = message
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        start_turn(state, &thread_id, &message_id, &text, &command_id)?;
        sequence = state.db.max_sequence();
    }
    publish_shell(state, &thread_id, sequence);
    let projection = state.db.thread_projection(&thread_id).ok_or("thread projection missing")?;
    Ok(json!({
        "threadId": thread_id,
        "projection": projection,
        "resumed": existing.is_some(),
        "sequence": sequence,
    }))
}

/// Handles orchestration.dispatchCommand.
pub fn dispatch_command(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
    let now = now();
    if kind == "message.dispatch" {
        let thread_id = cmd.get("threadId").and_then(Value::as_str).ok_or("threadId is required")?.to_string();
        let text = cmd.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let message_id = cmd
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let command_id = cmd.get("commandId").and_then(Value::as_str).unwrap_or("").to_string();
        let (sequence, _, _) = start_turn(state, &thread_id, &message_id, &text, &command_id)?;
        return Ok(json!({ "sequence": sequence }));
    }
    let thread_id = cmd.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
    let sequence = state.db.thread_command(cmd, &now)?;
    if kind == "thread.delete" {
        let _ = state.shell_changes.send(json!({
            "kind": "thread.removed", "sequence": sequence, "location": "active", "threadId": thread_id,
        }));
    } else if !thread_id.is_empty() {
        publish_shell(state, &thread_id, sequence);
        publish_thread(state, &thread_id);
    }
    Ok(json!({ "sequence": sequence }))
}

/// Records the user message and runs Codex in the background.
fn start_turn(
    state: &Arc<AppState>,
    thread_id: &str,
    message_id: &str,
    text: &str,
    command_id: &str,
) -> Result<(i64, i64, String), String> {
    let now = now();
    let result = state.db.add_user_message(thread_id, message_id, text, command_id, &now)?;
    publish_shell(state, thread_id, result.0);
    publish_thread(state, thread_id);
    state.prompt_suggestions.clear(thread_id);
    let thread = state.db.thread_payload(thread_id).ok_or("thread missing")?;
    let cwd = thread_cwd(state, &thread);
    let model = thread
        .get("modelSelection")
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let runtime_mode = thread
        .get("runtimeMode")
        .and_then(Value::as_str)
        .unwrap_or("full-access")
        .to_string();
    let effort = thread
        .get("modelSelection")
        .and_then(|m| m.get("options"))
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter()
                .find(|o| matches!(o.get("id").and_then(Value::as_str), Some("reasoningEffort") | Some("thinking")))
        })
        .and_then(|o| o.get("value"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let native = state.db.native_thread_id(thread_id);
    let state2 = state.clone();
    let thread_id2 = thread_id.to_string();
    let run_id = result.2.clone();
    let text = text.to_string();
    tokio::spawn(async move {
        let outcome = run_codex(&state2, &thread_id2, &cwd, model.as_deref(), effort.as_deref(), &runtime_mode, native.as_deref(), &text).await;
        let (reply, status) = match outcome {
            Ok(reply) => (reply, "completed"),
            Err(err) => (format!("Codex failed: {err}"), "failed"),
        };
        let now = crate::threads::now();
        let seq = state2
            .db
            .add_assistant_message(&thread_id2, &run_id, &reply, status, &now)
            .unwrap_or_else(|_| state2.db.max_sequence());
        publish_shell(&state2, &thread_id2, seq);
        publish_thread(&state2, &thread_id2);
        if status == "completed" {
            crate::prompt_suggestions::sample_after_turn(
                state2.clone(),
                thread_id2,
                run_id,
                text,
                reply,
                cwd,
                model,
            )
            .await;
        }
    });
    Ok(result)
}

async fn run_codex(
    state: &Arc<AppState>,
    thread_id: &str,
    cwd: &str,
    model: Option<&str>,
    effort: Option<&str>,
    runtime_mode: &str,
    native: Option<&str>,
    text: &str,
) -> Result<String, String> {
    let _ = std::fs::create_dir_all(cwd);
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg("codex");
        c
    } else {
        tokio::process::Command::new("codex")
    };
    cmd.arg("exec");
    if let Some(native) = native {
        cmd.arg("resume").arg(native);
    }
    cmd.arg("--json").arg("--skip-git-repo-check");
    if let Some(model) = model {
        cmd.arg("-m").arg(model);
    }
    if let Some(effort) = effort {
        if effort.chars().all(|c| c.is_ascii_alphanumeric()) {
            cmd.arg("-c").arg(format!("model_reasoning_effort=\"{effort}\""));
        }
    }
    let sandbox = match runtime_mode {
        "full-access" => "danger-full-access",
        "read-only" => "read-only",
        _ => "workspace-write",
    };
    if native.is_some() {
        // codex exec resume does not accept -s; set the sandbox through config.
        cmd.arg("-c").arg(format!("sandbox_mode=\"{sandbox}\""));
    } else {
        cmd.arg("-s").arg(sandbox);
    }
    cmd.arg(text);
    cmd.current_dir(cwd);
    cmd.env("T3CODE_THREAD_ID", thread_id);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| format!("cannot start codex: {e}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut reply = String::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "thread.started" {
            if let Some(id) = event.get("thread_id").and_then(Value::as_str) {
                state.db.set_native_thread_id(thread_id, id);
            }
        } else if kind == "item.completed" {
            if let Some(item) = event.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !reply.is_empty() {
                            reply.push_str("\n\n");
                        }
                        reply.push_str(t);
                    }
                }
            }
        } else if kind == "turn.failed" || kind == "error" {
            let msg = event
                .get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| event.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let _ = child.wait().await;
            return Err(msg.to_string());
        }
    }
    let mut stderr_text = String::new();
    if let Some(mut err) = child.stderr.take() {
        use tokio::io::AsyncReadExt;
        let _ = err.read_to_string(&mut stderr_text).await;
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    if reply.is_empty() {
        if !status.success() {
            let detail = stderr_text.trim();
            let detail = if detail.len() > 400 { &detail[detail.len() - 400..] } else { detail };
            return Err(if detail.is_empty() { format!("codex exited with {status}") } else { format!("codex exited with {status}: {detail}") });
        }
        reply = "(no reply)".to_string();
    }
    Ok(reply)
}
