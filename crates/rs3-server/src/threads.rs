//! Thread launch, messages and Codex sessions for the Rust server.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn now() -> String {
    iso(now_ms())
}

pub(super) fn publish_shell(state: &AppState, thread_id: &str, sequence: i64) {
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

pub(super) fn publish_thread(state: &AppState, thread_id: &str) {
    if let Some(projection) = state.db.thread_projection(thread_id) {
        let sequence = state.db.max_sequence();
        let _ = state.thread_changes.send((
            thread_id.to_string(),
            json!({ "kind": "snapshot", "snapshotSequence": sequence, "projection": projection }),
        ));
    }
}

pub(super) fn thread_cwd(state: &AppState, thread: &Value) -> String {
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
pub async fn launch_thread(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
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
        let mut command = message.clone();
        command["type"] = json!("message.dispatch");
        command["threadId"] = json!(thread_id);
        command["commandId"] = json!(command_id);
        sequence = crate::codex_app_server::dispatch(state, &command).await?;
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
pub async fn dispatch_command(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
    if crate::codex_app_server::handles(kind) {
        let sequence = crate::codex_app_server::dispatch(state, cmd).await?;
        return Ok(json!({ "sequence": sequence }));
    }
    let now = now();
    let thread_id = cmd.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
    let sequence = state.db.thread_command(cmd, &now)?;
    if kind == "thread.delete" {
        state.codex.retire(&thread_id);
        let _ = state.shell_changes.send(json!({
            "kind": "thread.removed", "sequence": sequence, "location": "active", "threadId": thread_id,
        }));
    } else if !thread_id.is_empty() {
        publish_shell(state, &thread_id, sequence);
        publish_thread(state, &thread_id);
    }
    Ok(json!({ "sequence": sequence }))
}
