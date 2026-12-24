use crate::orchestration::list;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

type Options = HashMap<String, String>;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/orchestration/shell", get(shell))
        .route("/api/orchestration/threads/{thread}", get(snapshot))
        .route(
            "/api/orchestration/threads/{thread}/{view}",
            get(thread_view),
        )
}

fn error(status: StatusCode, tag: &str, reason: &str) -> Response {
    let code = match status {
        StatusCode::UNAUTHORIZED => "auth_invalid",
        StatusCode::NOT_FOUND => "not_found",
        _ => "invalid_request",
    };
    (status, Json(json!({"_tag":tag, "code":code, "reason":reason,"traceId":uuid::Uuid::new_v4().to_string()}))).into_response()
}

fn unauthorized(headers: &HeaderMap) -> Response {
    let reason =
        if headers.contains_key(header::AUTHORIZATION) || headers.contains_key(header::COOKIE) {
            "invalid_credential"
        } else {
            "missing_credential"
        };
    error(
        StatusCode::UNAUTHORIZED,
        "EnvironmentAuthInvalidError",
        reason,
    )
}

fn missing_thread() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "EnvironmentResourceNotFoundError",
        "thread_not_found",
    )
}

async fn shell(
    State(state): State<Arc<AppState>>,
    Query(query): Query<Options>,
    headers: HeaderMap,
) -> Response {
    if crate::http::authenticate(&state, &headers).is_none() {
        return unauthorized(&headers);
    }
    let sequence = state.db.max_sequence();
    if query
        .get("resumeFrom")
        .and_then(|value| value.parse::<i64>().ok())
        .is_some_and(|after| crate::orchestration_shell::resumable(&state, after, sequence))
    {
        return Json(json!({"resumable":true})).into_response();
    }
    let snapshot = active_snapshot(&state, &query, sequence);
    Json(crate::orchestration_wire::shell(
        snapshot,
        flag(&query, "compactShell"),
        flag(&query, "compactIds"),
        &["projects", "threads", "archivedThreads"],
    ))
    .into_response()
}

fn flag(query: &Options, key: &str) -> bool {
    query.get(key).is_some_and(|value| value == "1")
}

pub(crate) fn active_snapshot(state: &AppState, query: &Options, snapshot_sequence: i64) -> Value {
    let mut threads = state.db.threads(false);
    let mut older = Value::Null;
    let is_hidden_child = |thread: &Value| {
        thread["lineage"]["relationshipToParent"] == "subagent"
            || thread["lineage"]["sideChat"] == true
            || thread["lineage"]["workflowStep"] == true
    };
    if query
        .get("omitIdleSubagents")
        .is_some_and(|value| value == "1")
    {
        let by_id: HashMap<_, _> = threads
            .iter()
            .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
            .collect();
        let mut keep = std::collections::HashSet::new();
        for row in &threads {
            if row["lineage"]["relationshipToParent"] != "subagent" || !live(row) {
                continue;
            }
            let mut current = Some(row);
            while let Some(row) = current {
                if row["lineage"]["relationshipToParent"] != "subagent" {
                    break;
                }
                let Some(id) = row["id"].as_str() else {
                    break;
                };
                if !keep.insert(id.to_owned()) {
                    break;
                }
                current = row["lineage"]["parentThreadId"]
                    .as_str()
                    .and_then(|parent| by_id.get(parent).copied());
            }
        }
        threads.retain(|row| {
            row["lineage"]["relationshipToParent"] != "subagent"
                || row["id"].as_str().is_some_and(|id| keep.contains(id))
        });
    }
    if query
        .get("omitOlderSettled")
        .is_some_and(|value| value == "1")
    {
        let mut dates: Vec<_> = threads
            .iter()
            .filter(|row| !is_hidden_child(row) && row["settledOverride"] == "settled")
            .filter_map(|row| row["settledAt"].as_str().map(str::to_owned))
            .collect();
        dates.sort_unstable_by(|a, b| b.cmp(a));
        let now = crate::threads::now();
        let before = dates.get(24).or_else(|| dates.last()).unwrap_or(&now);
        let mut counts = std::collections::BTreeMap::new();
        let ancestors: std::collections::HashSet<_> = threads
            .iter()
            .filter(|row| is_hidden_child(row))
            .flat_map(|row| {
                ["parentThreadId", "rootThreadId"]
                    .map(|key| row["lineage"][key].as_str().map(str::to_owned))
            })
            .flatten()
            .collect();
        threads.retain(|thread| {
            if !crate::orchestration::settled_before(thread, before, None)
                || is_hidden_child(thread)
            {
                return true;
            }
            if let Some(project) = thread["projectId"].as_str() {
                *counts.entry(project.to_owned()).or_insert(0_u64) += 1;
            }
            !thread["pinnedAt"].is_null()
                || thread["snoozedUntil"]
                    .as_str()
                    .is_some_and(|until| until > now.as_str())
                || live(thread)
                || thread["id"]
                    .as_str()
                    .is_some_and(|id| ancestors.contains(id))
        });
        older = json!({"before":before,"asOfSequence":snapshot_sequence,"counts":counts.into_iter()
            .map(|(id,count)| json!({"projectId":id,"count":count})).collect::<Vec<_>>()});
    }
    let projects = crate::orchestration_shell::projects(state);
    let mut snapshot = json!({"schemaVersion":2,"snapshotSequence":snapshot_sequence,
        "threads":threads,"archivedThreads":[],"projectIdentities":crate::orchestration_shell::identities(&projects),"projects":projects});
    if !older.is_null() {
        snapshot["olderSettled"] = older;
    }
    snapshot
}

fn live(row: &Value) -> bool {
    matches!(
        row["status"].as_str(),
        Some("preparing" | "starting" | "running" | "waiting" | "queued")
    ) || !row["pendingRuntimeRequest"].is_null()
}

async fn snapshot(
    State(state): State<Arc<AppState>>,
    Path(thread): Path<String>,
    headers: HeaderMap,
) -> Response {
    if crate::http::authenticate(&state, &headers).is_none() {
        return unauthorized(&headers);
    }
    match state.db.thread_projection(&thread) {
        Some(projection) => {
            Json(json!({"snapshotSequence":state.db.max_sequence(), "projection":projection}))
                .into_response()
        }
        None => missing_thread(),
    }
}

async fn thread_view(
    State(state): State<Arc<AppState>>,
    Path((thread, view)): Path<(String, String)>,
    Query(query): Query<Options>,
    headers: HeaderMap,
) -> Response {
    if crate::http::authenticate(&state, &headers).is_none() {
        return unauthorized(&headers);
    }
    let sequence = state.db.max_sequence();
    match view.as_str() {
        "transcript" => {
            let Some(projection) = state.db.thread_projection(&thread) else {
                return missing_thread();
            };
            let body = json!({
                "threadId":thread, "title":projection["thread"]["title"],
                "updatedAt":projection["updatedAt"], "items":projection["visibleTurnItems"],
            });
            if body.to_string().len() > 50 * 1024 * 1024 {
                return error(
                    StatusCode::BAD_REQUEST,
                    "EnvironmentRequestInvalidError",
                    "thread_transcript_too_large",
                );
            }
            Json(body).into_response()
        }
        "bounded" => {
            let Some(projection) = state.db.thread_projection_window(&thread, Some(502)) else {
                return missing_thread();
            };
            bounded(projection, sequence, &headers, &query)
        }
        "history" => {
            let windowed = state.db.thread_projection_window(&thread, Some(1202));
            let Some(mut projection) = windowed.or_else(|| state.db.thread_projection(&thread))
            else {
                return missing_thread();
            };
            if history_needs_full(&projection, &query) {
                if let Some(full) = state.db.thread_projection(&thread) {
                    projection = full;
                }
            }
            match history(&projection, sequence, &query) {
                Ok(page) => Json(page).into_response(),
                Err(()) => error(
                    StatusCode::BAD_REQUEST,
                    "EnvironmentRequestInvalidError",
                    "invalid_history_cursor",
                ),
            }
        }
        _ => missing_thread(),
    }
}

fn cursor(row: &Value, sequence: i64) -> String {
    URL_SAFE_NO_PAD.encode(
        json!({
            "v":1, "seq":sequence, "st":row["sourceThreadId"],
            "si":row["sourceItemId"], "p":row["position"], "o":row["item"]["ordinal"],
        })
        .to_string(),
    )
}

fn conversation(item: &Value) -> bool {
    !matches!(
        item["type"].as_str(),
        Some("command_execution" | "reasoning" | "file_change" | "dynamic_tool")
    )
}

fn work_item(item: &Value) -> bool {
    item["status"] == "completed"
        && item["persistentOutput"] != true
        && matches!(
            item["type"].as_str(),
            Some(
                "command_execution"
                    | "reasoning"
                    | "file_change"
                    | "file_search"
                    | "web_search"
                    | "dynamic_tool"
            )
        )
}

fn deferred_cursor(row: &Value, whole_turn: bool, subagents: bool) -> String {
    let mut result = json!({
        "v":1,"seq":0,"st":row["sourceThreadId"],"si":row["sourceItemId"],
        "p":row["item"].get("ordinal").unwrap_or(&row["position"]),"o":row["item"]["ordinal"],"inclusive":true,
    });
    if whole_turn {
        result["dt"] = json!(true);
        result["ds"] = json!(subagents);
    }
    URL_SAFE_NO_PAD.encode(result.to_string())
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Assistant text as the TypeScript fold classification reads it: bounded to 400 UTF-16 units.
fn bound_fold_text(text: &str) -> String {
    if text.is_empty() || utf16_len(text) <= 400 {
        return text.to_owned();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return " ".into();
    }
    if utf16_len(trimmed) <= 400 {
        return trimmed.to_owned();
    }
    "x".repeat(400)
}

#[derive(Clone)]
enum ReplyEntry {
    Assistant {
        id: String,
        text: String,
        phase: Option<String>,
        asynchronous: bool,
    },
    Steer,
    QuestionAnswer,
    InteractivePause,
    Reasoning,
    Work(Option<String>),
}

fn item_has_attachments(item: &Value) -> bool {
    item["hasAttachments"] == true || !list(item, "attachments").is_empty()
}

fn is_blank_settled_assistant(item: &Value) -> bool {
    item["type"] == "assistant_message"
        && item["streaming"] != true
        && !item_has_attachments(item)
        && !item["text"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .any(|c| !c.is_whitespace())
}

fn is_withdrawn_assistant(item: &Value) -> bool {
    item["type"] == "assistant_message"
        && item["status"] == "cancelled"
        && item["text"].as_str().unwrap_or_default().is_empty()
        && !item_has_attachments(item)
}

fn is_workspace_preparation(item: &Value) -> bool {
    item["isWorkspacePreparation"] == true
        || (item["type"] == "command_execution" && item["input"] == "Preparing workspace")
}

fn reply_entry(row: &Value) -> Option<ReplyEntry> {
    let item = &row["item"];
    let kind = item["type"].as_str().unwrap_or_default();
    if kind == "user_message" {
        return matches!(
            item["inputIntent"].as_str(),
            Some("steer" | "promoted_queued_to_steer")
        )
        .then_some(ReplyEntry::Steer);
    }
    if kind == "assistant_message" {
        if is_withdrawn_assistant(item) || is_blank_settled_assistant(item) {
            return None;
        }
        return Some(ReplyEntry::Assistant {
            id: row["sourceItemId"].as_str().unwrap_or_default().to_owned(),
            text: bound_fold_text(item["text"].as_str().unwrap_or_default()),
            phase: item["phase"].as_str().map(str::to_owned),
            asynchronous: item["delivery"] == "async",
        });
    }
    if matches!(kind, "checkpoint" | "system_notice" | "todo_list")
        || is_workspace_preparation(item)
    {
        return None;
    }
    if kind == "user_input_request" {
        return Some(
            if item["hasQuestionAnswer"] == true || item.get("questionAnswer").is_some() {
                ReplyEntry::QuestionAnswer
            } else {
                ReplyEntry::InteractivePause
            },
        );
    }
    if kind == "reasoning" {
        return Some(ReplyEntry::Reasoning);
    }
    if matches!(
        kind,
        "approval_request"
            | "secret_request"
            | "link_request"
            | "feedback_request"
            | "handoff_request"
    ) {
        return Some(ReplyEntry::InteractivePause);
    }
    Some(ReplyEntry::Work(if kind == "dynamic_tool" {
        item["toolName"].as_str().map(str::to_owned)
    } else {
        None
    }))
}

fn is_async_reply(entry: &ReplyEntry) -> bool {
    matches!(
        entry,
        ReplyEntry::Assistant {
            asynchronous: true,
            ..
        }
    )
}

fn terminal_reply_index(entries: &[ReplyEntry]) -> Option<usize> {
    entries.iter().rposition(|entry| {
        matches!(
            entry,
            ReplyEntry::Assistant {
                asynchronous: false,
                ..
            }
        )
    })
}

fn tool_matches(entry: &ReplyEntry, pattern: &regex::Regex) -> bool {
    matches!(entry, ReplyEntry::Work(Some(name)) if pattern.is_match(name))
}

fn reply_before(
    entries: &[ReplyEntry],
    index: usize,
    mut skip: impl FnMut(&ReplyEntry) -> bool,
) -> Option<&ReplyEntry> {
    for entry in entries[..index].iter().rev() {
        if matches!(entry, ReplyEntry::Reasoning) || skip(entry) {
            continue;
        }
        return matches!(entry, ReplyEntry::Assistant { .. }).then_some(entry);
    }
    None
}

fn looks_like_interim_narration(text: &str) -> bool {
    let start = regex::Regex::new(r"(?i)^(?:now )?(?:let me|i(?:['\x{2019}]ll| will| am|['\x{2019}]m) (?:now |going to )?(?:check|read|look|inspect|run|search|edit|update|fix|test|verify|start|open|create|write|build|investigate|fetch|pull|push|commit|wait|watch|review|compare|trace|find|grep|scan|query|continue|proceed|try|clean|kill|stop)|i(?:['\x{2019}]m| am) (?:now |still |currently )?(?:checking|reading|looking|inspecting|running|searching|editing|updating|fixing|testing|verifying|starting|opening|creating|writing|building|investigating|fetching|pulling|pushing|committing|waiting|watching|reviewing|comparing|tracing|finding|grepping|scanning|querying|continuing|proceeding|trying|cleaning|killing|stopping))\b").unwrap();
    let answer = regex::Regex::new(r"(?i)^(?:now )?let me\s+(?:just |briefly )?(?:take a (?:moment|second) to )?(?:know|be (?:clear|honest|direct|upfront|explicit)|summari[sz]e|explain|clarify|recap|answer|restate|reiterate)\b").unwrap();
    let trimmed = text.trim();
    start.is_match(trimmed) && !answer.is_match(trimmed)
}

fn rich_structure(text: &str) -> bool {
    regex::Regex::new(r"(?m)(?:^#{1,6}\s+\S|^\x60{3}|^\|.+\|\s*$)")
        .unwrap()
        .is_match(text)
}

fn list_items(text: &str) -> usize {
    regex::Regex::new(r"(?m)^\s*(?:[-*+]|\d+\.)\s+\S")
        .unwrap()
        .find_iter(text)
        .count()
}

fn is_short_interim_narration(text: &str) -> bool {
    utf16_len(text) < 320
        && !text.contains("\n\n")
        && !rich_structure(text)
        && list_items(text) == 0
        && looks_like_interim_narration(text)
}

fn is_thin_reply(text: &str) -> bool {
    utf16_len(text) <= 260 && !rich_structure(text) && list_items(text) < 2
}

fn steer_answer_ids(entries: &[ReplyEntry]) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    let mut awaiting = false;
    let mut candidate: Option<String> = None;
    for entry in entries {
        if matches!(entry, ReplyEntry::Reasoning) || is_async_reply(entry) {
            continue;
        }
        let reply = match entry {
            ReplyEntry::Assistant { id, .. } => Some(id),
            _ => None,
        };
        if let (Some(candidate), Some(reply)) = (&candidate, reply) {
            ids.insert(candidate.clone());
            ids.insert(reply.clone());
        }
        candidate = None;
        if matches!(entry, ReplyEntry::Steer) {
            awaiting = true;
        } else if let Some(reply) = reply {
            if awaiting {
                candidate = Some(reply.clone());
                awaiting = false;
            }
        }
    }
    ids
}

fn retained_reply_ids(entries: &[ReplyEntry]) -> std::collections::HashSet<String> {
    let question_tool =
        regex::Regex::new(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question)$").unwrap();
    let pause_tool =
        regex::Regex::new(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question|request_secret)$")
            .unwrap();
    let housekeeping = regex::Regex::new(r"(?i)(?:^|[._:/-])(?:watch_pull_request|unwatch_pull_request|link_pull_requests?|link_issue|t3_background_wait|taskstop|manage_task|t3_preview_close|preview_close|device_close|t3_thread_organize)$").unwrap();
    let mut retained = std::collections::HashSet::new();
    let assistant = |entry: &ReplyEntry| match entry {
        ReplyEntry::Assistant {
            id, text, phase, ..
        } => Some((id.clone(), text.trim().to_owned(), phase.clone())),
        _ => None,
    };
    for (index, entry) in entries.iter().enumerate() {
        if let ReplyEntry::Assistant { id, .. } = entry {
            if is_async_reply(entry) {
                retained.insert(id.clone());
                continue;
            }
        }
        if matches!(entry, ReplyEntry::QuestionAnswer) {
            let reply = reply_before(entries, index, |skipped| {
                is_async_reply(skipped) || tool_matches(skipped, &question_tool)
            });
            if let Some((id, _, phase)) = reply.and_then(assistant) {
                if phase.as_deref() != Some("commentary") {
                    retained.insert(id);
                }
            }
        }
        if matches!(entry, ReplyEntry::Steer) {
            let mut crossed_pause = false;
            let reply = reply_before(entries, index, |skipped| {
                if is_async_reply(skipped) {
                    return true;
                }
                let pause = matches!(
                    skipped,
                    ReplyEntry::InteractivePause | ReplyEntry::QuestionAnswer
                ) || tool_matches(skipped, &pause_tool);
                crossed_pause |= pause;
                pause
            });
            let Some((id, text, phase)) = reply.and_then(assistant) else {
                continue;
            };
            if phase.as_deref() == Some("commentary") {
                continue;
            }
            if crossed_pause || (utf16_len(&text) >= 120 && !is_short_interim_narration(&text)) {
                retained.insert(id);
            }
        }
    }
    let Some(terminal_index) = terminal_reply_index(entries) else {
        return retained;
    };
    let Some((_, terminal_text, _)) = assistant(&entries[terminal_index]) else {
        return retained;
    };
    if !is_thin_reply(&terminal_text) {
        return retained;
    }
    let mut housekeeping_tools = 0;
    let reply = reply_before(entries, terminal_index, |skipped| {
        if let ReplyEntry::Assistant { text, .. } = skipped {
            return is_async_reply(skipped) || utf16_len(text.trim()) < 180;
        }
        if !tool_matches(skipped, &housekeeping) {
            return false;
        }
        housekeeping_tools += 1;
        housekeeping_tools <= 4
    });
    if let Some((id, text, phase)) = reply.and_then(assistant) {
        if phase.is_none()
            && utf16_len(&text) as f64 >= utf16_len(&terminal_text) as f64 * 1.5
            && !is_short_interim_narration(&text)
        {
            retained.insert(id);
        }
    }
    retained
}

fn terminal_subagent(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("completed" | "failed" | "cancelled" | "interrupted")
    )
}

struct TurnFoldInfo {
    has_streaming_assistant: bool,
    has_live_subagent: bool,
    has_terminal_assistant: bool,
    terminal_assistant_index: usize,
    retained: std::collections::HashSet<String>,
}

fn turn_fold_info(rows: &[&Value]) -> TurnFoldInfo {
    let mut has_streaming_assistant = false;
    let mut has_live_subagent = false;
    let mut has_non_blank_async = false;
    let mut blank_fallback: Option<usize> = None;
    let mut entries = Vec::new();
    let mut entry_rows = Vec::new();
    let mut final_answers = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let item = &row["item"];
        if item["type"] == "assistant_message" {
            if item["streaming"] == true {
                has_streaming_assistant = true;
            }
            if item["phase"] == "final_answer" {
                final_answers.push(row["sourceItemId"].as_str().unwrap_or_default().to_owned());
            }
            if !is_withdrawn_assistant(item) {
                if item["delivery"] == "async" {
                    if !is_blank_settled_assistant(item) {
                        has_non_blank_async = true;
                    }
                } else {
                    blank_fallback = Some(index);
                }
            }
        } else if item["type"] == "subagent" && !terminal_subagent(&item["status"]) {
            has_live_subagent = true;
        }
        if let Some(entry) = reply_entry(row) {
            entries.push(entry);
            entry_rows.push(index);
        }
    }
    let terminal_non_blank = terminal_reply_index(&entries).map(|index| entry_rows[index]);
    let fallback = if !has_non_blank_async {
        blank_fallback
    } else {
        None
    };
    let has_terminal_assistant = terminal_non_blank.is_some() || fallback.is_some();
    let terminal_assistant_index = terminal_non_blank.or(fallback).unwrap_or(rows.len());
    let mut retained = retained_reply_ids(&entries);
    if has_terminal_assistant {
        retained.insert(
            rows[terminal_assistant_index]["sourceItemId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    retained.extend(final_answers);
    retained.extend(steer_answer_ids(&entries));
    TurnFoldInfo {
        has_streaming_assistant,
        has_live_subagent,
        has_terminal_assistant,
        terminal_assistant_index,
        retained,
    }
}

fn run_status<'a>(projection: &'a Value, item: &'a Value) -> &'a Value {
    if let Some(run) = item["runId"].as_str() {
        if let Some(found) = list(projection, "runs").iter().find(|row| row["id"] == run) {
            return &found["status"];
        }
    }
    &item["runStatus"]
}

fn defer_rows(
    rows: &[Value],
    projection: &Value,
    whole_turn: bool,
    retain: Option<&str>,
) -> Vec<Value> {
    let blocked: std::collections::HashSet<&str> = rows
        .iter()
        .filter_map(|row| {
            let item = &row["item"];
            let run = item["runId"].as_str()?;
            let interrupt = matches!(
                item["type"].as_str(),
                Some("run_interrupt_request" | "run_interrupt_result")
            ) && item["status"] != "cancelled";
            let error = item["type"] == "error"
                && item["status"] == "failed"
                && item["parentItemId"].is_null();
            (interrupt || error).then_some(run)
        })
        .collect();
    let latest_started = if whole_turn {
        list(projection, "runs")
            .iter()
            .filter(|run| run["status"] != "rolled_back" && !run["startedAt"].is_null())
            .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
            .and_then(|run| run["id"].as_str())
            .map(str::to_owned)
    } else {
        None
    };
    // Turn folding classifies each completed run from all of its rows.
    let mut infos = HashMap::<(String, String), TurnFoldInfo>::new();
    if whole_turn {
        let mut by_run = HashMap::<(String, String), Vec<&Value>>::new();
        for row in rows {
            let item = &row["item"];
            let Some(run) = item["runId"].as_str() else {
                continue;
            };
            if run_status(projection, item) != "completed" || blocked.contains(run) {
                continue;
            }
            let source = row["sourceThreadId"].as_str().unwrap_or_default();
            by_run
                .entry((source.to_owned(), run.to_owned()))
                .or_default()
                .push(row);
        }
        for (key, run_rows) in by_run {
            infos.insert(key, turn_fold_info(&run_rows));
        }
    }
    let mut groups = HashMap::<(String, String, usize, String), Vec<usize>>::new();
    let mut order = Vec::new();
    let mut segments = HashMap::<(String, String), usize>::new();
    for (index, row) in rows.iter().enumerate() {
        let item = &row["item"];
        let Some(run) = item["runId"].as_str() else {
            continue;
        };
        let source = row["sourceThreadId"].as_str().unwrap_or_default();
        let segment = segments
            .entry((source.to_owned(), run.to_owned()))
            .or_default();
        if item["type"] == "user_message" {
            *segment += 1;
        }
        if blocked.contains(run) {
            continue;
        }
        let status = run_status(projection, item);
        let mut eligible =
            (status == "completed" || item["attemptStatus"] == "superseded") && work_item(item);
        if !eligible && whole_turn && item["attemptStatus"] != "superseded" {
            if let Some(info) = infos.get(&(source.to_owned(), run.to_owned())) {
                let row_index = infos_index(rows, row, source, run, projection, &blocked);
                if !info.has_streaming_assistant
                    && row_index.is_some_and(|at| at < info.terminal_assistant_index)
                {
                    if item["type"] == "assistant_message" {
                        eligible = item["status"] == "completed"
                            && item["streaming"] != true
                            && item["delivery"] != "async"
                            && !item_has_attachments(item)
                            && !info
                                .retained
                                .contains(row["sourceItemId"].as_str().unwrap_or_default());
                    } else if item["type"] == "subagent" {
                        eligible = !info.has_live_subagent
                            && terminal_subagent(&item["status"])
                            && item["isWorkflowSubagent"] != true
                            && latest_started.as_deref() != Some(run);
                    } else if item["type"] == "checkpoint" {
                        eligible = info.has_terminal_assistant;
                    }
                }
            }
        }
        if eligible {
            let key = (
                source.to_owned(),
                run.to_owned(),
                *segment,
                item["attemptId"].as_str().unwrap_or_default().to_owned(),
            );
            if !groups.contains_key(&key) {
                order.push(key.clone());
            }
            groups.entry(key).or_default().push(index);
        }
    }
    let mut omitted = std::collections::HashSet::new();
    let mut anchors = HashMap::new();
    for key in order {
        let group = &groups[&key];
        let Some(start) = group
            .iter()
            .position(|index| work_item(&rows[*index]["item"]))
        else {
            continue;
        };
        let group = &group[start..];
        if group.len() <= 150 {
            continue;
        }
        let first = group[0];
        let last = *group.last().unwrap();
        let turns = whole_turn && group.iter().any(|index| !work_item(&rows[*index]["item"]));
        let subagents = group
            .iter()
            .any(|index| rows[*index]["item"]["type"] == "subagent");
        let mut folded = rows[first].clone();
        let mut marker = json!({"cursor":deferred_cursor(&rows[last],turns,subagents),
            "itemCount":group.len(),"lastOrdinal":rows[last]["item"]["ordinal"]});
        let mut omitted_content = false;
        for index in &group[1..] {
            if retain.is_some_and(|id| {
                rows[*index]["sourceItemId"] == id || rows[*index]["item"]["messageId"] == id
            }) {
                continue;
            }
            omitted.insert(*index);
            if matches!(
                rows[*index]["item"]["type"].as_str(),
                Some("assistant_message" | "subagent")
            ) {
                omitted_content = true;
            }
        }
        if turns && omitted_content {
            marker["deferredTurn"] = json!(true);
        }
        folded["item"]["deferredWork"] = marker;
        anchors.insert(first, folded);
    }
    rows.iter()
        .enumerate()
        .filter(|(index, _)| !omitted.contains(index))
        .map(|(index, row)| anchors.remove(&index).unwrap_or_else(|| row.clone()))
        .collect()
}

/// Index of a row among the rows of its run, as the turn fold info indexes them.
fn infos_index(
    rows: &[Value],
    row: &Value,
    source: &str,
    run: &str,
    projection: &Value,
    blocked: &std::collections::HashSet<&str>,
) -> Option<usize> {
    let mut index = 0;
    for candidate in rows {
        let item = &candidate["item"];
        if item["runId"].as_str() != Some(run)
            || candidate["sourceThreadId"].as_str().unwrap_or_default() != source
            || run_status(projection, item) != "completed"
            || blocked.contains(run)
        {
            continue;
        }
        if std::ptr::eq(candidate, row) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn compact_bodies(result: &mut Value, query: &Options, projection: bool) {
    let compact = flag(query, "compactItemBodies");
    let dedupe = flag(query, "dedupeBodies");
    if !compact && !dedupe {
        return;
    }
    let container = if projection {
        &mut result["projection"]
    } else {
        result
    };
    if compact {
        if let Some(records) = container.get_mut("subagents").and_then(Value::as_array_mut) {
            for row in records {
                crate::orchestration_wire::subagent_body(row);
            }
        }
    }
    let sources = json!({"messages":container["messages"]});
    for field in if projection {
        ["visibleTurnItems", "turnItems"]
    } else {
        ["items", ""]
    } {
        if let Some(records) = container.get_mut(field).and_then(Value::as_array_mut) {
            for row in records {
                let item = if field == "turnItems" {
                    row
                } else {
                    &mut row["item"]
                };
                crate::orchestration_wire::item_body(item, &sources, compact, dedupe);
            }
        }
    }
}

fn user_turn(item: &Value) -> bool {
    item["type"] == "user_message"
        && matches!(
            item["inputIntent"].as_str(),
            Some("turn_start" | "queued_turn")
        )
        && item["createdBy"].as_str().unwrap_or("user") == "user"
}

fn turn_start(item: &Value, started: &mut std::collections::HashSet<String>) -> bool {
    if item["type"] != "user_message" && item["type"] != "notification" {
        return false;
    }
    let first = item["runId"]
        .as_str()
        .is_some_and(|run| started.insert(run.to_owned()));
    if item["type"] == "notification" {
        first
    } else {
        user_turn(item)
            || item["inputIntent"] == "turn_start"
            || item["inputIntent"] == "queued_turn"
    }
}

fn row_window(
    items: &[Value],
    max_items: usize,
    max_with_turn: usize,
    max_turns: usize,
    max_raw_turns: usize,
    trim_unmatched: bool,
    bytes: usize,
) -> usize {
    let mut size = 0;
    let mut turns = 0;
    let mut raw_turns = 0;
    let mut started = std::collections::HashSet::new();
    let starts: Vec<_> = items
        .iter()
        .map(|row| turn_start(&row["item"], &mut started))
        .collect();
    let has_user = items.iter().any(|row| user_turn(&row["item"]));
    let max_items = if has_user { max_with_turn } else { max_items };
    let mut start = items.len();
    for (index, row) in items.iter().enumerate().rev() {
        if start < items.len()
            && (items.len() - start >= max_items
                || (has_user && (turns >= max_turns || raw_turns >= max_raw_turns)))
        {
            break;
        }
        size += row.to_string().len();
        if start < items.len() && size > bytes {
            break;
        }
        start = index;
        if user_turn(&row["item"]) {
            turns += 1;
        }
        if starts[index] {
            raw_turns += 1;
        }
    }
    if !has_user && trim_unmatched {
        start = start.max(items.len().saturating_sub(max_items.min(items.len())));
    }
    start
}

fn history_needs_full(projection: &Value, query: &Options) -> bool {
    let Some(encoded) = query.get("cursor") else {
        return false;
    };
    let Ok(decoded) = URL_SAFE_NO_PAD.decode(encoded) else {
        return false;
    };
    let Ok(cursor) = serde_json::from_slice::<Value>(&decoded) else {
        return false;
    };
    !list(projection, "visibleTurnItems")
        .iter()
        .any(|row| row["sourceItemId"] == cursor["si"] && row["sourceThreadId"] == cursor["st"])
}

fn bounded(mut projection: Value, sequence: i64, headers: &HeaderMap, query: &Options) -> Response {
    if let Some(plans) = projection["plans"].as_array_mut() {
        let latest = plans
            .iter()
            .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
            .max_by_key(|plan| plan["updatedAt"].as_str().unwrap_or_default().to_owned())
            .cloned();
        plans.retain(|plan| {
            plan["status"] == "active" || latest.as_ref().is_some_and(|row| row["id"] == plan["id"])
        });
    }
    if let Some(handoffs) = projection["contextHandoffs"].as_array_mut() {
        handoffs.retain(|handoff| matches!(handoff["status"].as_str(), Some("pending" | "ready")));
    }
    let items = list(&projection, "visibleTurnItems");
    let start = row_window(items, 75, 500, 10, 150, true, 1_048_576);
    let next = if start > 0 {
        items.get(start).map(|row| cursor(row, sequence))
    } else {
        None
    };
    let ordinal = items
        .iter()
        .rev()
        .find(|row| row["visibility"] == "local")
        .and_then(|row| row["item"]["ordinal"].as_u64());
    let window = if flag(query, "deferWork") {
        defer_rows(
            &items[start..],
            &projection,
            flag(query, "deferTurns"),
            None,
        )
    } else {
        items[start..].to_vec()
    };
    let selected: std::collections::HashSet<_> = window
        .iter()
        .filter_map(|row| row["item"]["messageId"].as_str().map(str::to_owned))
        .collect();
    let keep_runs: std::collections::HashSet<_> = list(&projection, "runs")
        .iter()
        .rev()
        .enumerate()
        .filter(|(index, run)| {
            *index == 0
                || matches!(
                    run["status"].as_str(),
                    Some("preparing" | "queued" | "starting" | "running" | "waiting")
                )
        })
        .filter_map(|(_, run)| run["id"].as_str().map(str::to_owned))
        .collect();
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|message| {
            message["id"]
                .as_str()
                .is_some_and(|id| selected.contains(id))
                || message["runId"]
                    .as_str()
                    .is_some_and(|run| keep_runs.contains(run))
                || message["workflowScript"] == true
                || message.get("delegatedCompletion").is_some()
                || (flag(query, "pruneOffWindowMessages") && message["role"] == "user")
        });
    }
    projection["turnItems"] = json!(window
        .iter()
        .filter(|row| row["visibility"] == "local")
        .map(|row| &row["item"])
        .collect::<Vec<_>>());
    projection["visibleTurnItems"] = json!(window);
    let mut result = json!({
        "snapshotSequence":sequence, "projection":projection, "historyCursor":next,
        "hasMoreHistory":start > 0, "latestLocalTurnOrdinal":ordinal,
    });
    compact_bodies(&mut result, query, true);
    if flag(query, "compactTurnItems") {
        result["projection"]["turnItems"] = json!([]);
        result["turnItemsOmitLocalVisible"] = json!(true);
    }
    if flag(query, "compactIds") {
        result = crate::orchestration_wire::record_ids(result, true);
    }
    let body = result.to_string();
    let digest = format!("{:x}", Sha256::digest(body.as_bytes()));
    let etag = format!("W/\"tbs-{}\"", &digest[..32]);
    let matched = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tags| {
            tags.split(',')
                .map(str::trim)
                .any(|tag| tag == "*" || tag.trim_start_matches("W/") == &etag[2..])
        });
    let mut response = if matched {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    };
    response
        .headers_mut()
        .insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    response
}

fn history(projection: &Value, sequence: i64, query: &Options) -> Result<Value, ()> {
    let encoded = query
        .get("cursor")
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .ok_or(())?;
    let decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| ())?;
    let cursor_data: Value = serde_json::from_slice(&decoded).map_err(|_| ())?;
    let position = cursor_data["p"].as_u64().ok_or(())?;
    if cursor_data["v"] != 1
        || cursor_data["seq"].as_u64().is_none()
        || !["st", "si"]
            .iter()
            .all(|key| cursor_data[key].as_str().is_some_and(|id| !id.is_empty()))
    {
        return Err(());
    }
    let rows = list(projection, "visibleTurnItems");
    let end = rows
        .iter()
        .position(|row| {
            row["sourceItemId"] == cursor_data["si"] && row["sourceThreadId"] == cursor_data["st"]
        })
        .map(|index| index + usize::from(cursor_data["inclusive"] == true))
        .unwrap_or_else(|| {
            if let Some(ordinal) = cursor_data["o"].as_u64() {
                rows.iter()
                    .position(|row| {
                        row["visibility"] == "local"
                            && row["sourceThreadId"] == cursor_data["st"]
                            && row["item"]["ordinal"].as_u64().is_some_and(|value| {
                                value > ordinal
                                    || (value == ordinal
                                        && row["sourceItemId"].as_str()
                                            >= cursor_data["si"].as_str())
                            })
                    })
                    .unwrap_or(rows.len())
            } else if cursor_data["inclusive"] == true {
                rows.iter()
                    .position(|row| {
                        row["sourceThreadId"] == cursor_data["st"]
                            && row["item"]["ordinal"]
                                .as_u64()
                                .or_else(|| row["position"].as_u64())
                                .is_some_and(|value| value > position)
                    })
                    .unwrap_or(rows.len())
            } else {
                rows.partition_point(|row| row["position"].as_u64().unwrap_or(0) < position)
            }
        });

    let through = query.get("throughEntryId").map(String::as_str);
    let anchor = through.and_then(|id| {
        rows[..end]
            .iter()
            .position(|row| row["sourceItemId"] == id || row["item"]["messageId"] == id)
    });
    let view = query.get("view").map(String::as_str);
    let mut detached = false;
    let mut end = end;
    let start = if view == Some("work") {
        anchor.ok_or(())?
    } else if let Some(anchor) = anchor.filter(|_| flag(query, "detach")) {
        let through_end = rows
            .iter()
            .skip(anchor + 1)
            .position(|row| row["item"]["type"] == "user_message")
            .map_or(end, |next| anchor + 1 + next)
            .min(end);
        detached = through_end < end;
        end = through_end;
        row_window(&rows[..end], 500, 500, 20, 150, false, 1_048_576)
    } else if anchor.is_some() {
        row_window(
            &rows[..end],
            4000,
            4000,
            usize::MAX,
            usize::MAX,
            false,
            8_388_608,
        )
    } else {
        row_window(&rows[..end], 150, 1000, 40, 300, true, 2_097_152)
    };
    let next = if start > 0 && view != Some("work") {
        rows.get(start).map(|row| cursor(row, sequence))
    } else {
        None
    };
    let mut items: Vec<_> = rows[start..end]
        .iter()
        .filter(|row| match view {
            Some("conversation") => conversation(&row["item"]),
            Some("work") => {
                let item = &row["item"];
                let first = &rows[start];
                let anchored = row["sourceThreadId"] == first["sourceThreadId"]
                    && item["runId"] == first["item"]["runId"]
                    && item["attemptId"] == first["item"]["attemptId"];
                let additional = cursor_data["dt"] == true
                    && ((item["type"] == "assistant_message"
                        && item["status"] == "completed"
                        && item["streaming"] != true)
                        || (item["type"] == "subagent"
                            && cursor_data["ds"] != false
                            && item["isWorkflowSubagent"] != true)
                        || item["type"] == "checkpoint");
                anchored && (work_item(item) || additional)
            }
            _ => true,
        })
        .cloned()
        .collect();
    if view.is_none() && flag(query, "deferWork") {
        items = defer_rows(&items, projection, flag(query, "deferTurns"), through);
    }
    let messages: Vec<_> = list(projection, "messages")
        .iter()
        .filter(|message| {
            items
                .iter()
                .any(|row| row["item"]["messageId"] == message["id"])
        })
        .collect();
    let subagents: Vec<_> = list(projection, "subagents")
        .iter()
        .filter(|subagent| {
            items
                .iter()
                .any(|row| row["item"]["subagentId"] == subagent["id"])
        })
        .collect();
    let mut result = json!({
        "snapshotSequence":sequence, "items":items, "nextCursor":next, "hasMoreHistory":next.is_some(),
        "messages":messages, "subagents":subagents,
    });
    if detached {
        result["detached"] = json!(true);
    }
    if view == Some("work") && cursor_data["dt"] == true {
        result["deferredTurn"] = json!(true);
    }
    if start > 0
        && !items
            .iter()
            .any(|row| row["item"]["type"] == "user_message")
        && rows[..start]
            .iter()
            .any(|row| row["item"]["type"] == "user_message")
    {
        result["hasEarlierUserMessage"] = json!(true);
    }
    compact_bodies(&mut result, query, false);
    if flag(query, "compactIds") {
        result = crate::orchestration_wire::record_ids(result, false);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_excludes_cursor_and_supports_conversation_view() {
        let row = |index, kind| {
            json!({"position":index,"sourceThreadId":"thread","sourceItemId":format!("item-{index}"),
            "item":{"ordinal":index,"type":kind}})
        };
        let rows = [
            row(3, "user_message"),
            row(5, "reasoning"),
            row(8, "assistant_message"),
        ];
        let query = HashMap::from([
            ("cursor".into(), cursor(&rows[2], 10)),
            ("view".into(), "conversation".into()),
        ]);
        let result = history(&json!({"visibleTurnItems":rows}), 12, &query).unwrap();
        assert_eq!(result["items"], json!([rows[0]]));
        assert_eq!(result["snapshotSequence"], 12);
        assert!(history(
            &json!({}),
            12,
            &HashMap::from([("cursor".into(), "%%%".into())])
        )
        .is_err());
    }

    #[test]
    fn history_falls_back_to_ordinal_when_the_cursor_item_is_gone() {
        let row = |index, kind| {
            json!({"position":index,"sourceThreadId":"thread","sourceItemId":format!("item-{index}"),
            "visibility":"local","item":{"ordinal":index,"type":kind,"inputIntent":"turn_start","createdBy":"user"}})
        };
        let rows = [
            row(1, "user_message"),
            row(2, "assistant_message"),
            row(3, "user_message"),
        ];
        let missing = URL_SAFE_NO_PAD.encode(
            json!({"v":1,"seq":10,"st":"thread","si":"item-missing","p":2,"o":2}).to_string(),
        );
        let result = history(
            &json!({"visibleTurnItems":rows}),
            12,
            &HashMap::from([("cursor".into(), missing)]),
        )
        .unwrap();
        assert_eq!(result["items"][0]["sourceItemId"], "item-1");
    }

    #[test]
    fn bounded_windows_keep_whole_user_turns() {
        let row = |index, kind| {
            json!({"position":index,"sourceThreadId":"thread","sourceItemId":format!("item-{index}"),
            "item":{"ordinal":index,"type":kind,"runId":format!("run-{index}"),
            "inputIntent": if kind == "user_message" { "turn_start" } else { "" },
            "createdBy":"user"}})
        };
        let mut rows = Vec::new();
        for turn in 0..12 {
            rows.push(row(turn * 2, "user_message"));
            rows.push(row(turn * 2 + 1, "assistant_message"));
        }
        assert!(row_window(&rows, 75, 500, 10, 150, true, 1_048_576) > 0);
    }
}
