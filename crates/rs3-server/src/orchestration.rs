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
        "orchestration.getArchivedShellSnapshot" => Ok(json!({
            "schemaVersion": 2, "snapshotSequence": db.max_sequence(),
            "projects": db.projects(), "threads": db.threads(true),
        })),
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
            Ok(json!({"snapshotSequence":db.max_sequence(), "threads":threads}))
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
            Ok(json!({"snapshotSequence":db.max_sequence(), "threads":rows.0, "counts":rows.1}))
        }
        "orchestration.getTurnItem" => {
            let thread = required(input, "threadId")?;
            let item = required(input, "itemId")?;
            Ok(json!({"item":db.turn_item(thread, item)?}))
        }
        "orchestration.getNativeChildWork" => crate::orchestration_native::query(state, input),
        "orchestration.searchThread" => search_thread(state, input),
        "orchestration.searchThreads" => search_threads(state, input),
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

pub(crate) fn query_error(method: &str, input: &Value, message: String) -> Value {
    match method {
        "orchestration.getTurnDiff" => {
            json!({"_tag":"OrchestrationGetTurnDiffError","message":message})
        }
        "orchestration.getFullThreadDiff" => {
            json!({"_tag":"OrchestrationGetFullThreadDiffError","message":message})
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

pub(crate) fn assert_codex_enabled(
    state: &AppState,
    project: &str,
    provider: &str,
) -> Result<(), String> {
    let settings = state.settings.current();
    if provider != "codex"
        || settings["providerInstances"][provider]["driver"]
            .as_str()
            .is_some_and(|driver| driver != "codex")
    {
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

fn searchable_text(item: &Value) -> &str {
    match item["type"].as_str() {
        Some("user_message" | "assistant_message") => item["text"].as_str().unwrap_or_default(),
        Some("proposed_plan") => item["markdown"].as_str().unwrap_or_default(),
        _ => "",
    }
}

pub(crate) fn search_thread(state: &AppState, input: &Value) -> Result<Value, String> {
    let query = required(input, "query")?.trim().to_lowercase();
    if query.chars().count() > 200 {
        return Err("Search query is too long".into());
    }
    let thread = required(input, "threadId")?;
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let mut navigation = Vec::new();
    let mut total = 0_usize;
    for row in list(&projection, "visibleTurnItems") {
        let item = &row["item"];
        let count = searchable_text(item).to_lowercase().matches(&query).count();
        if count == 0 {
            continue;
        }
        navigation.push(json!({
            "entryId": item.get("messageId").unwrap_or(&row["sourceItemId"]),
            "runId":item["runId"], "startIndex":total, "count":count,
        }));
        total += count;
    }
    let total_safe = total.max(1);
    let active = if let Some(index) = input["index"].as_u64() {
        (index as usize).min(total_safe - 1)
    } else {
        let start = navigation
            .iter()
            .find(|row| row["entryId"] == input["start"]["entryId"]);
        let index = start
            .map(|row| {
                row["startIndex"].as_u64().unwrap()
                    + input["start"]["occurrence"]
                        .as_u64()
                        .unwrap_or(0)
                        .min(row["count"].as_u64().unwrap())
            })
            .unwrap_or(0) as usize
            % total_safe;
        let offset = input["offset"].as_i64().unwrap_or(0);
        (index as i128 + i128::from(offset)).rem_euclid(total_safe as i128) as usize
    };
    let active_row = navigation
        .iter()
        .rposition(|row| row["startIndex"].as_u64().unwrap() as usize <= active);
    let hit = active_row.map(|idx| {
        let row = &navigation[idx];
        json!({"entryId":row["entryId"], "runId":row["runId"], "occurrence":active - row["startIndex"].as_u64().unwrap() as usize})
    });
    let nearby = if navigation.len() <= 17 {
        navigation.iter().collect::<Vec<_>>()
    } else {
        (0..17)
            .map(|idx| {
                &navigation
                    [(active_row.unwrap_or(0) + navigation.len() + idx - 8) % navigation.len()]
            })
            .collect()
    };
    Ok(json!({
        "complete":true, "snapshotSequence":state.db.max_sequence(), "totalMatches":total,
        "activeIndex":active, "match":hit, "navigation":nearby,
    }))
}

fn snippet(text: &str, words: &[&str]) -> Option<String> {
    let lower = text.to_lowercase();
    if !words.iter().all(|word| lower.contains(word)) {
        return None;
    }
    let first = lower.find(words[0]).unwrap_or_default();
    let before = lower[..first].chars().count().saturating_sub(55);
    Some(text.chars().skip(before).take(120).collect())
}

fn search_threads(state: &AppState, input: &Value) -> Result<Value, String> {
    let query = required(input, "query")?.trim().to_lowercase();
    if !(2..=200).contains(&query.chars().count()) {
        return Err("Invalid search query length".into());
    }
    let words: Vec<_> = query.split_whitespace().collect();
    let limit = input["limit"].as_u64().unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return Err("Invalid search limit".into());
    }
    let shells = state
        .db
        .threads(false)
        .into_iter()
        .chain(state.db.threads(true));
    let before = input["olderSettledBefore"].as_str();
    let mut matches = Vec::new();
    let mut older = Vec::new();
    for thread in shells.filter(|thread| project_matches(thread, input)) {
        let Some(id) = thread["id"].as_str() else {
            continue;
        };
        let Some(project) = thread["projectId"].as_str() else {
            continue;
        };
        let title_match = snippet(thread["title"].as_str().unwrap_or_default(), &words).is_some();
        let mut matching_message = None;
        let mut hits = 0;
        if input["titlesOnly"] != true {
            for message in state.db.thread_messages(id).iter().rev().take(200) {
                if !matches!(message["role"].as_str(), Some("assistant" | "user")) {
                    continue;
                }
                let Some(body) = snippet(message["text"].as_str().unwrap_or_default(), &words)
                else {
                    continue;
                };
                hits += 1;
                matching_message.get_or_insert_with(|| json!({
                    "threadId":id, "projectId":project, "source":message["role"],
                    "snippet":body, "messageCreatedAt":message["createdAt"], "messageId":message["id"],
                }));
            }
        }
        if let Some(mut found) = matching_message {
            found["hits"] = json!(hits);
            matches.push(found);
        }
        if title_match || hits > 0 {
            if thread["archivedAt"].is_null()
                && before.is_some_and(|date| settled_before(&thread, date, None))
            {
                older.push(thread);
            }
        }
    }
    matches.sort_by(|a, b| {
        b["messageCreatedAt"]
            .as_str()
            .cmp(&a["messageCreatedAt"].as_str())
    });
    matches.truncate(limit as usize);
    if before.is_none() {
        return Ok(json!({"matches":matches}));
    }
    older.truncate(limit as usize);
    Ok(json!({"matches":matches, "snapshotSequence":state.db.max_sequence(), "threads":older}))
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
