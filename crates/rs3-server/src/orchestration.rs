use crate::state::AppState;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(crate) fn required<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

pub(crate) fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(crate) fn request(state: &AppState, method: &str, input: &Value) -> Result<Value, String> {
    let db = &state.db;
    match method {
        "orchestration.getArchivedShellSnapshot" => Ok(crate::orchestration_wire::shell(
            json!({
                "schemaVersion": 2, "snapshotSequence": db.max_sequence(),
                "projects":crate::orchestration_shell::projects(state), "threads":db.threads(true),
            }),
            input["compactShell"] == true,
            input["compactIds"] == true,
            &["projects", "threads"],
        )),
        "orchestration.getThreadTitles" | "orchestration.getThreadLinkMetadata" => {
            let ids = input["threadIds"]
                .as_array()
                .ok_or("threadIds is required")?;
            let metadata = method == "orchestration.getThreadLinkMetadata";
            let mut result = Map::new();
            for id in ids {
                let id = id.as_str().ok_or("invalid thread id")?;
                if let Some(thread) = db.thread_payload(id) {
                    let value = if metadata {
                        json!({"title": thread["title"], "projectId": thread["projectId"]})
                    } else {
                        thread["title"].clone()
                    };
                    result.insert(id.to_owned(), value);
                }
            }
            Ok(Value::Object(result))
        }
        "orchestration.getThreadFamily" => {
            let id = required(input, "threadId")?;
            let ancestry = db.thread_payload(id);
            let root = ancestry
                .as_ref()
                .and_then(|thread| thread["lineage"]["rootThreadId"].as_str())
                .unwrap_or(id);
            let threads: Vec<_> = db
                .threads(false)
                .into_iter()
                .filter(|thread| thread["id"] == root || thread["lineage"]["rootThreadId"] == root)
                .collect();
            Ok(crate::orchestration_wire::shell(
                json!({"snapshotSequence":db.max_sequence(), "threads":threads}),
                input["compactShell"] == true,
                input["compactIds"] == true,
                &["threads"],
            ))
        }
        "orchestration.getWorktreeThreadIds" => {
            let path = required(input, "worktreePath")?;
            let real = real_worktree(path);
            let mut canonical = std::collections::HashMap::new();
            let ids: Vec<_> = db
                .thread_worktrees()
                .into_iter()
                .filter(|(_, stored)| {
                    within_path(path, stored) || {
                        let value = canonical
                            .entry(stored.clone())
                            .or_insert_with(|| real_worktree(stored));
                        within_path(&real, value)
                    }
                })
                .map(|(id, _)| id)
                .collect();
            Ok(json!({"threadIds":ids}))
        }
        "orchestration.getOlderSettledThreads" => {
            let rows = older_settled(db.threads(false), input)?;
            Ok(crate::orchestration_wire::shell(
                json!({"snapshotSequence":db.max_sequence(), "threads":rows.0, "counts":rows.1}),
                input["compactShell"] == true,
                input["compactIds"] == true,
                &["threads", "counts"],
            ))
        }
        "orchestration.getTurnItem" => {
            let thread = required(input, "threadId")?;
            let item = required(input, "itemId")?;
            Ok(json!({"item":db.turn_item(thread, item)?}))
        }
        "orchestration.getNativeChildWork" => crate::orchestration_native::query(state, input),
        "orchestration.searchThread" => crate::orchestration_search::search_thread(state, input),
        "orchestration.searchThreads" => crate::orchestration_search::search_threads(state, input),
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff" => {
            crate::orchestration_checkpoints::diff(
                state,
                input,
                method.ends_with("getFullThreadDiff"),
            )
        }
        _ => Err("Invalid orchestration query".into()),
    }
}

pub(crate) fn launch_error(input: &Value, message: String) -> Value {
    let mut error = json!({
        "_tag":"OrchestrationV2ThreadLaunchError", "commandId":input["commandId"],
        "projectId":input["projectId"], "message":message,
    });
    if let Some(thread) = input.get("threadId") {
        error["threadId"] = thread.clone();
    }
    if message == "Thread ID is already in use" {
        error["threadIdTaken"] = json!(true);
    }
    error
}

pub(crate) fn dispatch_error(input: &Value, message: String) -> Value {
    json!({
        "_tag":"OrchestrationV2DispatchCommandError", "commandId":input["commandId"],
        "commandType":input["type"], "message":message, "detail":message,
    })
}

fn diff_error_cause(input: &Value, message: &str, full: bool) -> Value {
    let operation = if full {
        "CheckpointDiffQuery.getFullThreadDiff"
    } else {
        "CheckpointDiffQuery.getTurnDiff"
    };
    let thread = input["threadId"].clone();
    if message.contains("Thread '") && message.contains("not found") {
        return json!({"_tag":"CheckpointThreadNotFoundError","operation":operation,"threadId":thread});
    }
    if message.contains("Workspace path missing") {
        return json!({"_tag":"CheckpointWorkspacePathMissingError","operation":operation,"threadId":thread});
    }
    if message.contains("Turn diff range exceeds current turn count") {
        return json!({
            "_tag":"CheckpointTurnRangeUnavailableError",
            "operation":operation,
            "threadId":thread,
            "requestedTurnCount":input["toTurnCount"],
            "availableTurnCount": message.rsplit("current ").next().and_then(|tail| tail.trim_end_matches('.').parse::<u64>().ok()),
        });
    }
    if message.contains("Checkpoint ref is unavailable for turn") {
        let turn = message
            .rsplit("turn ")
            .next()
            .and_then(|tail| tail.trim_end_matches('.').parse::<u64>().ok());
        let checkpoint = if turn == input["toTurnCount"].as_u64() {
            "to"
        } else {
            "from"
        };
        return json!({
            "_tag":"CheckpointRefUnavailableError",
            "operation":operation,
            "threadId":thread,
            "turnCount":turn,
            "checkpoint":checkpoint,
        });
    }
    if let Ok(cause) = serde_json::from_str::<Value>(message) {
        if cause.get("_tag").is_some() {
            return cause;
        }
    }
    json!({"message": message})
}

pub(crate) fn query_error(method: &str, input: &Value, message: String) -> Value {
    match method {
        // The TS handlers report every diff failure under one message and keep the cause.
        "orchestration.getTurnDiff" => {
            json!({"_tag":"OrchestrationGetTurnDiffError","message":"Failed to load turn diff","cause":diff_error_cause(input, &message, false)})
        }
        "orchestration.getFullThreadDiff" => {
            json!({"_tag":"OrchestrationGetFullThreadDiffError","message":"Failed to load full thread diff","cause":diff_error_cause(input, &message, true)})
        }
        "orchestration.searchThread" | "orchestration.searchThreadStream" => {
            json!({"_tag":"OrchestrationV2SearchThreadError","cause":message})
        }
        "orchestration.searchThreads" => {
            json!({"_tag":"OrchestrationSearchThreadsError","message":message})
        }
        "orchestration.getTurnItem" => {
            json!({"_tag":"OrchestrationV2GetThreadProjectionError","threadId":input["threadId"],"message":message})
        }
        "orchestration.getNativeChildWork" => {
            json!({"_tag":"OrchestrationV2GetNativeChildWorkError","threadId":input["threadId"],"cause":message})
        }
        "orchestration.forceStopThread" => {
            let mut error =
                json!({"_tag":"OrchestrationV2ForceStopThreadError","threadId":input["threadId"]});
            if message.starts_with("A new turn started") {
                error["reason"] = json!("superseded");
            }
            error
        }
        _ => json!({"_tag":"OrchestrationV2GetShellSnapshotError","message":message}),
    }
}

pub(crate) fn provider_driver(state: &AppState, instance: &str) -> Option<&'static str> {
    let settings = state.settings.current();
    match settings["providerInstances"][instance]["driver"]
        .as_str()
        .unwrap_or(instance)
    {
        "codex" => Some("codex"),
        "claudeAgent" => Some("claudeAgent"),
        "cursor" => Some("cursor"),
        "fx" => Some("fx"),
        "opencode" => Some("opencode"),
        "antigravity" => Some("antigravity"),
        "kiro" => Some("kiro"),
        "pi" => Some("pi"),
        "muse" => Some("muse"),
        "acpRegistry" => Some("acpRegistry"),
        other if other.starts_with("acp:") => Some("acpRegistry"),
        _ => None,
    }
}

pub(crate) fn assert_provider_enabled(
    state: &AppState,
    project: &str,
    provider: &str,
) -> Result<(), String> {
    let settings = state.settings.current();
    if provider_driver(state, provider).is_none() {
        return Err("Provider is not available in the Rust server".into());
    }
    let enabled = settings["projectSettingsOverrides"][project]["providerInstances"][provider]
        ["enabled"]
        .as_bool()
        .or_else(|| settings["providerInstances"][provider]["enabled"].as_bool())
        .unwrap_or(true);
    if !enabled {
        return Err("Provider is disabled for this project".into());
    }
    Ok(())
}

fn real_worktree(path: &str) -> String {
    if path.starts_with("\\\\") || path.starts_with("//") {
        return path.to_owned();
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_else(|| path.to_owned())
}

fn within_path(root: &str, child: &str) -> bool {
    use std::path::{Component, Path};
    fn normalize(raw: &str) -> Option<String> {
        let path = Path::new(raw);
        let mut normalized = std::path::PathBuf::new();
        for part in path.components() {
            if part == Component::ParentDir {
                if !normalized.pop() {
                    return None;
                }
            } else {
                normalized.push(part.as_os_str());
            }
        }
        let value = normalized.to_str()?.to_owned();
        Some(if cfg!(windows) {
            value.to_lowercase().replace('/', "\\")
        } else {
            value
        })
    }
    match (normalize(root), normalize(child)) {
        (Some(root), Some(child)) => Path::new(&child).starts_with(root),
        _ => false,
    }
}

fn project_matches(thread: &Value, input: &Value) -> bool {
    input["projectIds"]
        .as_array()
        .is_none_or(|ids| ids.contains(&thread["projectId"]))
}

pub(crate) fn settled_before(thread: &Value, before: &str, cursor_id: Option<&str>) -> bool {
    thread["settledAt"].as_str().is_some_and(|settled| {
        settled < before
            || (settled == before && cursor_id.is_some_and(|id| thread["id"].as_str() > Some(id)))
    }) && thread["settledOverride"] == "settled"
        && thread["delegatedFrom"].is_null()
        && thread["lineage"]["relationshipToParent"] != "subagent"
        && thread["lineage"]["sideChat"] != true
}

fn older_settled(
    mut threads: Vec<Value>,
    input: &Value,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let before = required(&input["before"], "settledAt")?;
    let cursor = input["before"]["threadId"].as_str();
    let limit = input["limit"]
        .as_u64()
        .filter(|limit| *limit <= 50)
        .ok_or("Invalid limit")?;
    threads
        .retain(|thread| project_matches(thread, input) && settled_before(thread, before, cursor));
    if limit == 0 {
        let mut counts = BTreeMap::new();
        for thread in &threads {
            if let Some(project) = thread["projectId"].as_str() {
                *counts.entry(project).or_insert(0_u64) += 1;
            }
        }
        return Ok((
            Vec::new(),
            counts
                .into_iter()
                .map(|(id, count)| json!({"projectId":id, "count":count}))
                .collect(),
        ));
    }
    threads.sort_by(|a, b| {
        b["settledAt"]
            .as_str()
            .cmp(&a["settledAt"].as_str())
            .then(a["id"].as_str().cmp(&b["id"].as_str()))
    });
    threads.truncate(limit as usize);
    Ok((threads, Vec::new()))
}

pub(crate) fn command_rpc(
    state: &std::sync::Arc<AppState>,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::rpc::Out>,
    id: crate::rpc::ReqId,
    mut input: Value,
    launch: bool,
) {
    use crate::rpc::{failure, success};
    let state = std::sync::Arc::clone(state);
    let tx = tx.clone();
    tokio::spawn(async move {
        let reply = if launch {
            match crate::threads::prepare_client_launch(&state, &mut input) {
                Err(message) => Err(launch_error(&input, message)),
                Ok(()) => crate::threads::launch_thread(&state, &input)
                    .await
                    .map_err(|message| launch_error(&input, message)),
            }
        } else {
            crate::threads::dispatch_command(&state, &input)
                .await
                .map_err(|message| dispatch_error(&input, message))
        };
        let _ = tx.send(match reply {
            Ok(value) => success(&id, value),
            Err(error) => failure(&id, error),
        });
    });
}

pub(crate) fn stop_workflow_rpc(
    state: &std::sync::Arc<AppState>,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::rpc::Out>,
    id: crate::rpc::ReqId,
    input: Value,
) {
    let state = std::sync::Arc::clone(state);
    let tx = tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(
            match crate::orchestration_runs::stop_workflow(&state, &input).await {
                Ok(value) => crate::rpc::success(&id, value),
                Err(error) => crate::rpc::failure(&id, error),
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_paging_is_stable_at_equal_times_and_counts_by_project() {
        let row = |id: &str, project: &str| json!({"id":id, "projectId":project, "settledAt":"2026-01-01","settledOverride":"settled"});
        let rows = vec![row("c", "one"), row("a", "two"), row("b", "one")];
        let (page, _) = older_settled(
            rows.clone(),
            &json!({
                "before":{"settledAt":"2026-01-01","threadId":"a"}, "limit":2,
            }),
        )
        .unwrap();
        assert_eq!(
            page.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["b", "c"]
        );
        let (page, counts) = older_settled(
            rows,
            &json!({
                "before":{"settledAt":"2026-01-02"}, "limit":0, "projectIds":["one"],
            }),
        )
        .unwrap();
        assert!(page.is_empty());
        assert_eq!(counts, [json!({"projectId":"one","count":2})]);
    }

    #[test]
    fn worktree_membership_uses_path_components() {
        assert!(within_path("base/tree", "base/tree/task"));
        assert!(!within_path("base/tree", "base/trees/task"));
        assert!(!within_path("base/tree", "base/tree/../elsewhere"));
    }
}
