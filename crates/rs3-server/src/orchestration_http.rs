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
            let Some(mut projection) = state.db.thread_projection(&thread) else {
                return missing_thread();
            };
            annotate_attempts(&state, &mut projection);
            bounded(
                projection,
                thread_sequence(&state, &thread, sequence),
                &headers,
                &query,
                &state,
            )
        }
        "history" => {
            let Some(mut projection) = state.db.thread_projection(&thread) else {
                return missing_thread();
            };
            annotate_attempts(&state, &mut projection);
            let stored = stored_turn_items(&state, &thread);
            match history(
                &projection,
                thread_sequence(&state, &thread, sequence),
                &query,
                &stored,
            ) {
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

fn thread_sequence(state: &AppState, thread: &str, fallback: i64) -> i64 {
    let conn = state.db.conn.lock().unwrap();
    conn.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1",
        [thread],
        |row| row.get(0),
    )
    .unwrap_or(fallback)
}

fn cursor(row: &Value, sequence: i64) -> String {
    let mut payload = json!({
        "v":1, "seq":sequence, "st":row["sourceThreadId"],
        "si":row["sourceItemId"], "p":row["position"],
    });
    // Inherited rows carry no local ordinal, as the TS history cursor does.
    if row["visibility"] == "local" {
        payload["o"] = row["item"]["ordinal"].clone();
    }
    URL_SAFE_NO_PAD.encode(payload.to_string())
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
    if item["runStatus"].is_string() {
        return &item["runStatus"];
    }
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
    inline_limit: usize,
    turn_fold_keys: Option<&std::collections::HashSet<(String, String)>>,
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
            if turn_fold_keys
                .is_some_and(|keys| !keys.contains(&(source.to_owned(), run.to_owned())))
            {
                continue;
            }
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
        if group.len() <= inline_limit {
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

/// Rows of the deferred-turn group anchored at the given index, as the TS work expansion plans it
/// with an inline limit of 0. subagents follows the cursor's issued subagent flag.
fn deferred_turn_group(
    rows: &[Value],
    projection: &Value,
    anchor: usize,
    subagents: Option<bool>,
) -> Option<std::collections::HashSet<usize>> {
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
    let latest_started = list(projection, "runs")
        .iter()
        .filter(|run| run["status"] != "rolled_back" && !run["startedAt"].is_null())
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
        .and_then(|run| run["id"].as_str())
        .map(str::to_owned);
    let anchor_row = &rows[anchor];
    let anchor_run = anchor_row["item"]["runId"].as_str()?;
    let anchor_source = anchor_row["sourceThreadId"].as_str().unwrap_or_default();
    let anchor_key = (anchor_source.to_owned(), anchor_run.to_owned());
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
        let key = (source.to_owned(), run.to_owned());
        if key != anchor_key {
            continue;
        }
        by_run.entry(key).or_default().push(row);
    }
    let mut infos = HashMap::<(String, String), TurnFoldInfo>::new();
    for (key, run_rows) in by_run {
        infos.insert(key, turn_fold_info(&run_rows));
    }
    let mut groups = HashMap::<(String, String, usize, String), Vec<usize>>::new();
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
        if !eligible && item["attemptStatus"] != "superseded" {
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
                        eligible = match subagents {
                            Some(false) => false,
                            Some(true) => item["isWorkflowSubagent"] != true,
                            None => {
                                !info.has_live_subagent
                                    && terminal_subagent(&item["status"])
                                    && item["isWorkflowSubagent"] != true
                                    && latest_started.as_deref() != Some(run)
                            }
                        };
                    } else if item["type"] == "checkpoint" {
                        eligible = info.has_terminal_assistant;
                    }
                }
            }
        }
        if eligible {
            groups
                .entry((
                    source.to_owned(),
                    run.to_owned(),
                    *segment,
                    item["attemptId"].as_str().unwrap_or_default().to_owned(),
                ))
                .or_default()
                .push(index);
        }
    }
    for group in groups.values() {
        let Some(start) = group
            .iter()
            .position(|index| work_item(&rows[*index]["item"]))
        else {
            continue;
        };
        let group = &group[start..];
        if group[0] == anchor {
            return Some(group.iter().copied().collect());
        }
    }
    None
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
    let unmatched_limit = max_items;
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
    if turns == 0 && trim_unmatched {
        start = start.max(items.len().saturating_sub(unmatched_limit.min(items.len())));
    }
    start
}

/// Turn rows carry the attempt their node's latest attempt names, and whether their work
/// output stays inline, as the TS history index joins them.
/// Start of the bounded window: local rows count twice, as the snapshot carries them
/// in both visible rows and turn items, like the TS bounded projection.
fn row_window_bounded(items: &[Value], bytes: usize, thread_id: &str) -> usize {
    let mut size = 0;
    let mut turns = 0;
    let mut raw_turns = 0;
    let mut started = std::collections::HashSet::new();
    let starts: Vec<_> = items
        .iter()
        .map(|row| turn_start(&row["item"], &mut started))
        .collect();
    let has_user = items.iter().any(|row| user_turn(&row["item"]));
    let max_items = if has_user { 500 } else { 75 };
    let mut start = items.len();
    for (index, row) in items.iter().enumerate().rev() {
        if start < items.len()
            && (items.len() - start >= max_items || (has_user && (turns >= 10 || raw_turns >= 150)))
        {
            break;
        }
        size += row.to_string().len();
        if row["visibility"] == "local" || row["sourceThreadId"] == thread_id {
            size += row["item"].to_string().len();
        }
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
    if turns == 0 {
        start = start.max(items.len().saturating_sub(75.min(items.len())));
    }
    start
}

fn annotate_attempts(state: &AppState, projection: &mut Value) {
    let conn = state.db.conn.lock().unwrap();
    let mut attempts: HashMap<(String, String), Vec<(i64, String, String)>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT run_id, root_node_id, attempt_ordinal, attempt_id, status FROM orchestration_v2_projection_run_attempts",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        }) {
            for (run, root, ordinal, id, status) in rows.flatten() {
                attempts.entry((run, root)).or_default().push((ordinal, id, status));
            }
        }
    }
    let mut roots: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT node_id, root_node_id FROM orchestration_v2_projection_nodes")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (node, root) in rows.flatten() {
                roots.insert(node, root);
            }
        }
    }
    // Inherited rows belong to the source thread's runs, which this projection does not list,
    // so each row carries its run's status the way the TS history index joins it.
    let mut run_statuses: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT run_id, status FROM orchestration_v2_projection_runs")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (run, status) in rows.flatten() {
                run_statuses.insert(run, status);
            }
        }
    }
    let mut inline: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT turn_item_id FROM orchestration_v2_projection_turn_items WHERE inline_work_output = 1",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            inline.extend(rows.flatten());
        }
    }
    drop(conn);
    let Some(rows) = projection["visibleTurnItems"].as_array_mut() else {
        return;
    };
    for row in rows {
        let id = row["sourceItemId"].as_str().unwrap_or_default().to_owned();
        let run = row["item"]["runId"].as_str().map(str::to_owned);
        let node = row["item"]["nodeId"].as_str().map(str::to_owned);
        if inline.contains(&id) {
            row["item"]["persistentOutput"] = json!(true);
        }
        let Some(run) = run else { continue };
        if let Some(status) = run_statuses.get(&run) {
            row["item"]["runStatus"] = json!(status);
        }
        let root = node
            .as_ref()
            .and_then(|node| roots.get(node).cloned())
            .or(node);
        let Some(root) = root else { continue };
        if let Some(list) = attempts.get(&(run, root)) {
            if let Some((_, attempt, status)) = list.iter().max_by_key(|(ordinal, _, _)| *ordinal) {
                row["item"]["attemptId"] = json!(attempt);
                row["item"]["attemptStatus"] = json!(status);
            }
        }
    }
}

fn message_order(left: &Value, right: &Value, field: &str) -> std::cmp::Ordering {
    left[field]
        .as_str()
        .unwrap_or_default()
        .cmp(right[field].as_str().unwrap_or_default())
        .then_with(|| {
            left["id"]
                .as_str()
                .unwrap_or_default()
                .cmp(right["id"].as_str().unwrap_or_default())
        })
}

fn ids_of(items: &[Value], key: &str) -> std::collections::HashSet<String> {
    items
        .iter()
        .filter_map(|item| item[key].as_str().map(str::to_owned))
        .collect()
}

fn idle_compaction_message(message: &Value) -> bool {
    message["role"] == "user"
        && message["text"]
            .as_str()
            .is_some_and(|text| text.trim().to_lowercase() == "/compact")
        && message
            .get("attachments")
            .and_then(Value::as_array)
            .is_none_or(|attachments| attachments.is_empty())
        && (!message["idleCompaction"].is_null()
            || (message["createdBy"] == "agent" && message["creationSource"] == "server"))
}

fn silent_shell_run(run: &Value, messages: &[Value], items: &[Value]) -> bool {
    if run["status"] == "failed" {
        return false;
    }
    let Some(user) = run["userMessageId"].as_str() else {
        return false;
    };
    let idle = messages
        .iter()
        .any(|message| message["id"] == user && idle_compaction_message(message));
    if !idle {
        return false;
    }
    let run_id = run["id"].as_str().unwrap_or_default();
    !items.iter().any(|item| {
        item["runId"] == run_id && item["type"] == "compaction" && item["status"] == "failed"
    })
}

/// Keeps the bounded snapshot's runs and related records to the window cohort, as the TS
/// bounded projection loads them.
fn retain_bounded_records(projection: &mut Value, turn_items: &[Value]) {
    let cohort_runs = ids_of(turn_items, "runId");
    let cohort_nodes = ids_of(turn_items, "nodeId");
    let cohort_provider_threads = ids_of(turn_items, "providerThreadId");
    let cohort_provider_turns = ids_of(turn_items, "providerTurnId");
    let cohort_checkpoints = ids_of(turn_items, "checkpointId");
    let runs = list(projection, "runs").to_vec();
    let messages = list(projection, "messages").to_vec();
    let all_items = list(projection, "turnItems").to_vec();
    let latest_todo_run = list(projection, "plans")
        .iter()
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
        .filter_map(|plan| {
            let run = plan["runId"].as_str()?;
            let ordinal =
                runs.iter().find(|candidate| candidate["id"] == run)?["ordinal"].as_i64()?;
            Some((
                ordinal,
                run.to_owned(),
                plan["providerThreadId"].as_str().map(str::to_owned),
            ))
        })
        .max_by_key(|(ordinal, _, _)| *ordinal);
    let mut kept_runs = cohort_runs.clone();
    for run in &runs {
        if matches!(
            run["status"].as_str(),
            Some("queued" | "preparing" | "starting" | "running" | "waiting")
        ) {
            if let Some(id) = run["id"].as_str() {
                kept_runs.insert(id.to_owned());
            }
        }
    }
    if let Some((_, run, _)) = &latest_todo_run {
        kept_runs.insert(run.clone());
        if let Some(latest) = runs
            .iter()
            .filter(|run| !run["providerThreadId"].is_null() && !run["startedAt"].is_null())
            .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
            .and_then(|run| run["id"].as_str())
        {
            kept_runs.insert(latest.to_owned());
        }
    }
    let mut shell_candidates: Vec<&Value> = runs.iter().collect();
    shell_candidates.sort_by(|a, b| {
        b["ordinal"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["ordinal"].as_i64().unwrap_or(0))
            .then_with(|| {
                b["id"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(a["id"].as_str().unwrap_or_default())
            })
    });
    for candidate in shell_candidates {
        if candidate["status"] == "queued" && candidate["queueHeld"] == true {
            continue;
        }
        if silent_shell_run(candidate, &messages, &all_items) {
            continue;
        }
        let cancelled_before_start = candidate["status"] == "cancelled"
            && candidate["startedAt"].is_null()
            && !candidate["completedAt"].is_null();
        if cancelled_before_start {
            let ordinal = candidate["ordinal"].as_i64().unwrap_or(0);
            let completed = candidate["completedAt"].as_str().unwrap_or_default();
            let outlived = runs.iter().any(|earlier| {
                earlier["ordinal"].as_i64().unwrap_or(0) < ordinal
                    && earlier["status"] != "queued"
                    && !silent_shell_run(earlier, &messages, &all_items)
                    && (earlier["completedAt"].is_null()
                        || earlier["completedAt"].as_str().unwrap_or_default() >= completed)
            });
            if outlived {
                continue;
            }
        }
        if let Some(id) = candidate["id"].as_str() {
            kept_runs.insert(id.to_owned());
        }
        break;
    }
    if let Some(runs) = projection["runs"].as_array_mut() {
        runs.retain(|run| run["id"].as_str().is_some_and(|id| kept_runs.contains(id)));
    }
    if let Some(attempts) = projection["attempts"].as_array_mut() {
        attempts.retain(|attempt| {
            matches!(
                attempt["status"].as_str(),
                Some("pending" | "starting" | "running" | "waiting")
            ) || attempt["runId"]
                .as_str()
                .is_some_and(|run| cohort_runs.contains(run))
        });
    }
    if let Some(nodes) = projection["nodes"].as_array_mut() {
        nodes.retain(|node| {
            node["id"]
                .as_str()
                .is_some_and(|id| cohort_nodes.contains(id))
        });
    }
    if let Some(subagents) = projection["subagents"].as_array_mut() {
        subagents.retain(|subagent| {
            matches!(
                subagent["status"].as_str(),
                Some("pending" | "starting" | "running" | "waiting" | "idle")
            ) || subagent["runId"]
                .as_str()
                .is_some_and(|run| cohort_runs.contains(run))
                || subagent["parentNodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
        });
    }
    if let Some(turns) = projection["providerTurns"].as_array_mut() {
        turns.retain(|turn| {
            matches!(
                turn["status"].as_str(),
                Some("starting" | "running" | "waiting")
            ) || turn["id"]
                .as_str()
                .is_some_and(|id| cohort_provider_turns.contains(id))
                || turn["nodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
        });
    }
    let todo_provider_thread = latest_todo_run
        .as_ref()
        .and_then(|(_, _, provider)| provider.clone());
    if let Some(threads) = projection["providerThreads"].as_array_mut() {
        threads.retain(|thread| {
            thread["status"] == "active"
                || thread["id"]
                    .as_str()
                    .is_some_and(|id| cohort_provider_threads.contains(id))
                || thread["ownerNodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
                || todo_provider_thread
                    .as_deref()
                    .is_some_and(|id| thread["id"] == id)
        });
    }
    if let Some(requests) = projection["runtimeRequests"].as_array_mut() {
        requests.retain(|request| {
            matches!(request["status"].as_str(), Some("pending" | "waiting"))
                || request["nodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
                || request["providerTurnId"]
                    .as_str()
                    .is_some_and(|id| cohort_provider_turns.contains(id))
        });
    }
    let latest_finished = list(projection, "checkpoints")
        .iter()
        .filter(|checkpoint| {
            checkpoint["status"] == "ready" && !checkpoint["appRunOrdinal"].is_null()
        })
        .max_by_key(|checkpoint| checkpoint["appRunOrdinal"].as_i64().unwrap_or(0))
        .and_then(|checkpoint| checkpoint["id"].as_str().map(str::to_owned));
    if let Some(checkpoints) = projection["checkpoints"].as_array_mut() {
        checkpoints.retain(|checkpoint| {
            matches!(checkpoint["status"].as_str(), Some("pending" | "capturing"))
                || (checkpoint["runId"].is_null()
                    && checkpoint["ordinalWithinScope"] == 0
                    && checkpoint["status"] == "ready")
                || latest_finished
                    .as_deref()
                    .is_some_and(|id| checkpoint["id"] == id)
                || checkpoint["id"]
                    .as_str()
                    .is_some_and(|id| cohort_checkpoints.contains(id))
                || checkpoint["runId"]
                    .as_str()
                    .is_some_and(|run| cohort_runs.contains(run))
                || checkpoint["nodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
        });
    }
    let provider_threads = list(projection, "providerThreads").to_vec();
    if let Some(sessions) = projection["providerSessions"].as_array_mut() {
        let cohort_sessions: std::collections::HashSet<String> = provider_threads
            .iter()
            .filter(|thread| {
                thread["id"]
                    .as_str()
                    .is_some_and(|id| cohort_provider_threads.contains(id))
            })
            .filter_map(|thread| thread["providerSessionId"].as_str().map(str::to_owned))
            .collect();
        sessions.retain(|session| {
            matches!(
                session["status"].as_str(),
                Some("starting" | "running" | "waiting")
            ) || session["id"]
                .as_str()
                .or_else(|| session["providerSessionId"].as_str())
                .is_some_and(|id| cohort_sessions.contains(id))
        });
    }
    let cohort_handoffs: std::collections::HashSet<String> = turn_items
        .iter()
        .filter(|item| item["type"] == "handoff")
        .filter_map(|item| item["contextHandoffId"].as_str().map(str::to_owned))
        .collect();
    if let Some(transfers) = projection["contextTransfers"].as_array_mut() {
        transfers.retain(|transfer| {
            matches!(
                transfer["status"].as_str(),
                Some("pending" | "running" | "waiting")
            ) || transfer["targetRunId"]
                .as_str()
                .is_some_and(|run| cohort_runs.contains(run))
                || transfer["contextHandoffId"]
                    .as_str()
                    .is_some_and(|id| cohort_handoffs.contains(id))
        });
    }
    if let Some(scopes) = projection["checkpointScopes"].as_array_mut() {
        scopes.retain(|scope| {
            scope["kind"] == "manual"
                || scope["runId"]
                    .as_str()
                    .is_some_and(|run| cohort_runs.contains(run))
                || scope["nodeId"]
                    .as_str()
                    .is_some_and(|node| cohort_nodes.contains(node))
        });
    }
}

/// Messages a bounded snapshot keeps, as the TS bounded projection retains them.
fn retain_bounded_messages(projection: &mut Value, turn_items: &[Value], prune: bool) {
    let runs = list(projection, "runs").to_vec();
    let mut wanted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut retained_runs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let latest = runs
        .iter()
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
        .and_then(|run| run["id"].as_str())
        .map(str::to_owned);
    for run in &runs {
        let id = run["id"].as_str().unwrap_or_default();
        let active = matches!(
            run["status"].as_str(),
            Some("preparing" | "starting" | "running" | "waiting" | "queued")
        );
        if latest.as_deref() == Some(id) || active {
            retained_runs.insert(id.to_owned());
            if let Some(user) = run["userMessageId"].as_str() {
                wanted.insert(user.to_owned());
            }
        }
    }
    if !prune {
        // Without pruning, the snapshot keeps the messages of its turn items, of the latest
        // run and of active or queued runs, plus delegated and workflow messages, as the TS
        // bounded projection does.
        let mut kept = ids_of(turn_items, "messageId");
        for run in &runs {
            let id = run["id"].as_str().unwrap_or_default();
            let active = matches!(
                run["status"].as_str(),
                Some("preparing" | "starting" | "running" | "waiting" | "queued")
            );
            if (latest.as_deref() == Some(id) || active) && run["userMessageId"].is_string() {
                kept.insert(run["userMessageId"].as_str().unwrap_or_default().to_owned());
            }
        }
        if let Some(messages) = projection["messages"].as_array_mut() {
            messages.retain(|message| {
                message["id"].as_str().is_some_and(|id| kept.contains(id))
                    || message["runId"].as_str().is_some_and(|run| {
                        latest.as_deref() == Some(run)
                            || runs.iter().any(|candidate| {
                                candidate["id"] == run
                                    && matches!(
                                        candidate["status"].as_str(),
                                        Some(
                                            "queued"
                                                | "preparing"
                                                | "starting"
                                                | "running"
                                                | "waiting"
                                        )
                                    )
                            })
                    })
                    || message.get("delegatedCompletion").is_some()
                    || message["workflowScript"] == true
            });
        }
        return;
    }
    for item in turn_items {
        if let Some(id) = item["messageId"].as_str() {
            wanted.insert(id.to_owned());
        }
    }
    let turn_runs: std::collections::HashSet<String> = turn_items
        .iter()
        .filter_map(|item| item["runId"].as_str().map(str::to_owned))
        .collect();
    let mut latest_assistant_runs = retained_runs.clone();
    for provider_thread in list(projection, "providerThreads") {
        for task in list(provider_thread, "pendingBackgroundTasks") {
            if let Some(run) = task["runId"].as_str() {
                latest_assistant_runs.insert(run.to_owned());
            }
        }
    }
    for checkpoint in list(projection, "checkpoints") {
        if let Some(run) = checkpoint["runId"].as_str() {
            latest_assistant_runs.insert(run.to_owned());
        }
    }
    for handoff in list(projection, "contextHandoffs") {
        if let Some(id) = handoff["summaryMessageId"].as_str() {
            wanted.insert(id.to_owned());
        }
    }
    for run in &runs {
        if let Some(id) = run["delegatedCompletion"]["delivery"]["messageId"].as_str() {
            wanted.insert(id.to_owned());
        }
        let id = run["id"].as_str().unwrap_or_default();
        if (latest_assistant_runs.contains(id) || turn_runs.contains(id))
            && run["userMessageId"].as_str().is_some()
        {
            wanted.insert(run["userMessageId"].as_str().unwrap_or_default().to_owned());
        }
    }
    let messages = list(projection, "messages").to_vec();
    if let Some(latest_user) = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .max_by(|a, b| message_order(a, b, "updatedAt"))
    {
        if let Some(id) = latest_user["id"].as_str() {
            wanted.insert(id.to_owned());
        }
    }
    let thread = &projection["thread"];
    if thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider"
    {
        if let Some(first_user) = messages
            .iter()
            .filter(|message| message["role"] == "user")
            .min_by(|a, b| message_order(a, b, "createdAt"))
        {
            if let Some(id) = first_user["id"].as_str() {
                wanted.insert(id.to_owned());
            }
        }
    }
    for run in &latest_assistant_runs {
        if let Some(message) = messages
            .iter()
            .filter(|message| {
                message["runId"].as_str() == Some(run.as_str())
                    && message["role"] == "assistant"
                    && message["streaming"] != true
            })
            .max_by(|a, b| message_order(a, b, "createdAt"))
        {
            if let Some(id) = message["id"].as_str() {
                wanted.insert(id.to_owned());
            }
        }
    }
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|message| {
            message["id"].as_str().is_some_and(|id| wanted.contains(id))
                || message["streaming"] == true
                || (message["role"] == "user"
                    && message["runId"]
                        .as_str()
                        .is_some_and(|run| latest_assistant_runs.contains(run)))
                || message["workflowScript"] == true
        });
    }
}

/// Pending approval and question cards outlive their turn's window, as the TS bounded snapshot keeps them.
fn pending_cards(
    state: &AppState,
    thread: &str,
    retained: &std::collections::HashSet<String>,
) -> Vec<Value> {
    let conn = state.db.conn.lock().unwrap();
    let mut cards = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT item.payload_json, item.ordinal, item.turn_item_id
         FROM orchestration_v2_projection_runtime_requests AS request
         CROSS JOIN orchestration_v2_projection_turn_items AS item
           ON item.node_id = request.node_id
           AND item.type IN ('approval_request', 'user_input_request')
           AND json_extract(item.payload_json, '$.requestId') = request.runtime_request_id
         WHERE request.thread_id = ?1 AND request.status = 'pending'
           AND item.thread_id = ?1",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![thread], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) {
            for (payload, ordinal, id) in rows.flatten() {
                if retained.contains(&id) {
                    continue;
                }
                if let Ok(item) = serde_json::from_str::<Value>(&payload) {
                    cards.push((ordinal, id, item));
                }
            }
        }
    }
    cards.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    cards.into_iter().map(|(_, _, item)| item).collect()
}

fn checkpoint_files_total(files: &[Value]) -> Value {
    json!({
        "count": files.len(),
        "additions": files.iter().filter_map(|file| file["additions"].as_u64()).sum::<u64>(),
        "deletions": files.iter().filter_map(|file| file["deletions"].as_u64()).sum::<u64>(),
    })
}

fn cap_checkpoint_files(value: &mut Value) {
    let Some(files) = value.get("files").and_then(Value::as_array).cloned() else {
        return;
    };
    if files.len() <= 200 || !value["filesTotal"].is_null() {
        return;
    }
    value["filesTotal"] = checkpoint_files_total(&files);
    value["files"] = json!(files.into_iter().take(200).collect::<Vec<_>>());
}

fn project_checkpoint_for_wire(value: &mut Value) {
    cap_checkpoint_files(value);
    let intermediate = value["appRunOrdinal"].is_null()
        && value["runId"].is_null()
        && value["ordinalWithinScope"].as_i64().unwrap_or(0) > 0;
    if intermediate && value["conversationOnly"] != true {
        value["conversationOnly"] = json!(true);
    }
}

/// Caps checkpoint file lists and marks intermediate baselines, as the TS wire projection does
/// before a bounded snapshot is windowed.
fn project_checkpoints_for_wire(projection: &mut Value) {
    if let Some(checkpoints) = projection
        .get_mut("checkpoints")
        .and_then(Value::as_array_mut)
    {
        for checkpoint in checkpoints {
            project_checkpoint_for_wire(checkpoint);
        }
    }
    if let Some(items) = projection
        .get_mut("turnItems")
        .and_then(Value::as_array_mut)
    {
        for item in items {
            if item["type"] == "checkpoint" {
                project_checkpoint_for_wire(item);
            }
        }
    }
    if let Some(rows) = projection
        .get_mut("visibleTurnItems")
        .and_then(Value::as_array_mut)
    {
        for row in rows {
            if row["item"]["type"] == "checkpoint" {
                project_checkpoint_for_wire(&mut row["item"]);
            }
        }
    }
}

/// A newest turn whose rows that stay visible already exceed the turn row budget is
/// paged from inside that turn, so TypeScript leaves turn folding off for it.
fn long_bounded_turn(rows: &[Value], projection: &Value) -> bool {
    let latest = rows
        .iter()
        .filter(|row| row["visibility"] != "inherited" && user_turn(&row["item"]))
        .filter_map(row_ordinal)
        .max();
    let Some(latest) = latest else {
        return true;
    };
    let superseded: std::collections::HashSet<&str> = list(projection, "attempts")
        .iter()
        .filter(|attempt| attempt["status"] == "superseded")
        .filter_map(|attempt| attempt["runId"].as_str())
        .collect();
    let live = list(projection, "runs")
        .iter()
        .filter(|run| {
            matches!(
                run["status"].as_str(),
                Some("queued" | "preparing" | "starting" | "running" | "waiting")
            ) && !run["id"].as_str().is_some_and(|id| superseded.contains(id))
        })
        .min_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
        .and_then(|run| run["id"].as_str())
        .map(str::to_owned);
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        if row["visibility"] == "inherited" {
            continue;
        }
        let Some(ordinal) = row_ordinal(row) else {
            continue;
        };
        if ordinal < latest {
            continue;
        }
        let item = &row["item"];
        let live_row = live.as_deref().is_some_and(|id| item["runId"] == id);
        let work = matches!(
            item["type"].as_str(),
            Some(
                "command_execution"
                    | "reasoning"
                    | "file_change"
                    | "file_search"
                    | "web_search"
                    | "dynamic_tool"
            )
        );
        if work && !live_row {
            continue;
        }
        let turn_candidate = matches!(
            item["type"].as_str(),
            Some("assistant_message" | "subagent" | "checkpoint")
        ) && item["runId"].is_string()
            && run_status(projection, item) == "completed"
            && item["attemptStatus"] != "superseded"
            && rows.iter().any(|anchor| {
                anchor["visibility"] != "inherited"
                    && anchor["item"]["runId"] == item["runId"]
                    && work_item(&anchor["item"])
                    && row_ordinal(anchor).is_some_and(|at| at < ordinal)
            });
        if turn_candidate && !live_row {
            continue;
        }
        seen.insert(ordinal);
    }
    seen.len() > 500
}

fn bounded(
    mut projection: Value,
    sequence: i64,
    headers: &HeaderMap,
    query: &Options,
    state: &AppState,
) -> Response {
    project_checkpoints_for_wire(&mut projection);
    let watermark = list(&projection, "turnItems")
        .iter()
        .filter_map(|item| item["ordinal"].as_u64())
        .max();
    let all_plans = projection["plans"].clone();
    let all_handoffs = projection["contextHandoffs"].clone();
    let run_ordinals: HashMap<String, i64> = list(&projection, "runs")
        .iter()
        .filter_map(|run| Some((run["id"].as_str()?.to_owned(), run["ordinal"].as_i64()?)))
        .collect();
    let latest_todo = list(&projection, "plans")
        .iter()
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
        .filter_map(|plan| {
            let ordinal = run_ordinals.get(plan["runId"].as_str()?)?;
            Some((*ordinal, plan["id"].clone()))
        })
        .max_by_key(|(ordinal, _)| *ordinal)
        .map(|(_, id)| id);
    let live_runs: std::collections::HashSet<String> = list(&projection, "runs")
        .iter()
        .filter(|run| {
            matches!(
                run["status"].as_str(),
                Some("queued" | "preparing" | "starting" | "running" | "waiting")
            )
        })
        .filter_map(|run| run["id"].as_str().map(str::to_owned))
        .collect();
    let kept_plan = |plan: &Value| {
        let settled_todo = plan["kind"] == "todo_list"
            && plan["runId"]
                .as_str()
                .is_some_and(|run| !live_runs.contains(run));
        (plan["status"] == "active" && !settled_todo)
            || latest_todo.as_ref().is_some_and(|id| plan["id"] == *id)
    };
    if let Some(plans) = projection["plans"].as_array_mut() {
        plans.retain(kept_plan);
    }
    if let Some(handoffs) = projection["contextHandoffs"].as_array_mut() {
        handoffs.retain(|handoff| matches!(handoff["status"].as_str(), Some("pending" | "ready")));
    }
    let unfolded = list(&projection, "visibleTurnItems");
    // Folding happens before the window is chosen, so the window counts the rows that stay.
    let has_user_turn = unfolded
        .iter()
        .any(|row| row["visibility"] != "inherited" && user_turn(&row["item"]));
    let fold_turns =
        flag(query, "deferTurns") && has_user_turn && !long_bounded_turn(unfolded, &projection);
    let folded = if flag(query, "deferWork") && has_user_turn {
        // Bounded folding reads the local thread's turn items, so inherited fork rows stay.
        let local: Vec<Value> = unfolded
            .iter()
            .filter(|row| row["visibility"] != "inherited")
            .cloned()
            .collect();
        let folded_local = defer_rows(&local, &projection, fold_turns, None, 150, None);
        let kept: std::collections::HashMap<String, Value> = folded_local
            .into_iter()
            .filter_map(|row| {
                let id = row["sourceItemId"].as_str()?.to_owned();
                Some((id, row))
            })
            .collect();
        unfolded
            .iter()
            .filter_map(|row| {
                if row["visibility"] == "inherited" {
                    Some(row.clone())
                } else {
                    row["sourceItemId"]
                        .as_str()
                        .and_then(|id| kept.get(id).cloned())
                }
            })
            .collect()
    } else {
        unfolded.to_vec()
    };
    let items = folded.as_slice();
    // Control state cannot be paged, and dependency cards take their reserve from the
    // window's half of the budget, as the TS bounded projection sizes its window.
    let pending_ids: std::collections::HashSet<String> = list(&projection, "runtimeRequests")
        .iter()
        .filter(|request| request["status"] == "pending")
        .filter_map(|request| request["id"].as_str().map(str::to_owned))
        .collect();
    let dependency = |item: &Value| {
        item["type"] == "run_interrupt_request"
            || (matches!(
                item["type"].as_str(),
                Some("user_input_request" | "approval_request")
            ) && item["requestId"]
                .as_str()
                .is_some_and(|request| pending_ids.contains(request)))
    };
    let dependency_reserve: usize = list(&projection, "turnItems")
        .iter()
        .filter(|item| dependency(item))
        .map(|item| item.to_string().len())
        .sum();
    let mut control = projection.clone();
    control["messages"] = json!([]);
    control["turnItems"] = json!([]);
    control["visibleTurnItems"] = json!([]);
    let control_bytes = control.to_string().len();
    let budget = (1_048_576usize / 2).saturating_sub(dependency_reserve).max(
        1_048_576usize
            .saturating_sub(dependency_reserve)
            .saturating_sub(control_bytes)
            .saturating_sub(1_024),
    );
    let thread_id = projection["thread"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let start = row_window_bounded(items, budget, &thread_id);
    let next = if start > 0 {
        items.get(start).map(|row| cursor(row, sequence))
    } else {
        None
    };
    let mut window = items[start..].to_vec();
    for (position, row) in window.iter_mut().enumerate() {
        if row["position"] != json!(position) {
            row["position"] = json!(position);
        }
    }
    let mut turn_items: Vec<Value> = window
        .iter()
        .filter(|row| row["visibility"] == "local" || row["sourceThreadId"] == thread_id.as_str())
        .map(|row| row["item"].clone())
        .collect();
    let retained: std::collections::HashSet<String> = turn_items
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    let thread_id = projection["thread"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut pending = pending_cards(state, &thread_id, &retained);
    let pending_ids: std::collections::HashSet<String> = list(&projection, "runtimeRequests")
        .iter()
        .filter(|request| request["status"] == "pending")
        .filter_map(|request| request["id"].as_str().map(str::to_owned))
        .collect();
    for item in list(&projection, "turnItems") {
        let id = item["id"].as_str().unwrap_or_default();
        if retained.contains(id) || pending.iter().any(|card| card["id"] == id) {
            continue;
        }
        let dependency = item["type"] == "run_interrupt_request"
            || (matches!(
                item["type"].as_str(),
                Some("user_input_request" | "approval_request")
            ) && item["requestId"]
                .as_str()
                .is_some_and(|request| pending_ids.contains(request)));
        if dependency {
            pending.push(item.clone());
        }
    }
    if !pending.is_empty() {
        // Retained cards follow the window rows, ordered among themselves by ordinal and id,
        // as the TS bounded projection appends them.
        pending.sort_by(|left, right| {
            left["ordinal"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&right["ordinal"].as_i64().unwrap_or(0))
                .then_with(|| {
                    left["id"]
                        .as_str()
                        .unwrap_or_default()
                        .cmp(right["id"].as_str().unwrap_or_default())
                })
        });
        turn_items.extend(pending);
    }
    retain_bounded_messages(
        &mut projection,
        &turn_items,
        flag(query, "pruneOffWindowMessages"),
    );
    let visible_plans: std::collections::HashSet<String> = turn_items
        .iter()
        .filter(|item| matches!(item["type"].as_str(), Some("proposed_plan" | "todo_list")))
        .filter_map(|item| item["planId"].as_str().map(str::to_owned))
        .collect();
    let visible_handoffs: std::collections::HashSet<String> = turn_items
        .iter()
        .filter(|item| item["type"] == "handoff")
        .filter_map(|item| item["contextHandoffId"].as_str().map(str::to_owned))
        .collect();
    if let Some(plans) = all_plans.as_array() {
        let plans: Vec<Value> = plans
            .iter()
            .filter(|plan| {
                kept_plan(plan)
                    || plan["id"]
                        .as_str()
                        .is_some_and(|id| visible_plans.contains(id))
            })
            .map(|plan| {
                let mut plan = plan.clone();
                if !kept_plan(&plan) {
                    if plan["kind"] == "proposed_plan" {
                        plan["markdown"] = json!("");
                    } else if let Some(object) = plan.as_object_mut() {
                        object.remove("explanation");
                    }
                    plan["detailInTurnItem"] = json!(true);
                }
                plan
            })
            .collect();
        projection["plans"] = json!(plans);
    }
    if let Some(handoffs) = all_handoffs.as_array() {
        let handoffs: Vec<Value> = handoffs
            .iter()
            .filter(|handoff| {
                matches!(handoff["status"].as_str(), Some("pending" | "ready"))
                    || handoff["id"]
                        .as_str()
                        .is_some_and(|id| visible_handoffs.contains(id))
            })
            .map(|handoff| {
                let mut handoff = handoff.clone();
                if !matches!(handoff["status"].as_str(), Some("pending" | "ready")) {
                    handoff["detailInTurnItem"] = json!(true);
                }
                // The wire projection drops handoff history and delivery item ids, and clears the summary.
                if let Some(object) = handoff.as_object_mut() {
                    object.remove("history");
                    if let Some(delivery) =
                        object.get_mut("delivery").and_then(Value::as_object_mut)
                    {
                        delivery.remove("omittedItemIds");
                        delivery.remove("runId");
                        delivery.insert("itemIds".into(), json!([]));
                    }
                }
                handoff["summaryText"] = json!("");
                handoff
            })
            .collect();
        projection["contextHandoffs"] = json!(handoffs);
    }
    projection["turnItems"] = json!(turn_items);
    projection["visibleTurnItems"] = json!(window);
    retain_bounded_records(&mut projection, &turn_items);
    // The watermark is the newest local turn item, including retained dependency cards.
    let ordinal = watermark;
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

fn row_ordinal(row: &Value) -> Option<i64> {
    row["item"]["ordinal"]
        .as_i64()
        .or_else(|| row["position"].as_i64())
}

fn detached_jump_applies(
    projection: &Value,
    thread_id: &str,
    cursor: &Value,
    rows: &[Value],
    end: usize,
    through: Option<&str>,
    stored: &[StoredTurnItem],
) -> bool {
    if cursor["st"].as_str() != Some(thread_id) {
        return false;
    }
    if projection["thread"]["forkedFrom"]["type"] == "run" {
        return false;
    }
    let Some(through) = through else {
        return false;
    };
    let Some(anchor_index) = rows[..end]
        .iter()
        .position(|row| row["sourceItemId"] == through || row["item"]["messageId"] == through)
    else {
        return false;
    };
    let from = cursor["si"]
        .as_str()
        .and_then(|id| stored.iter().find(|item| item.id == id))
        .map(|item| item.ordinal)
        .or_else(|| cursor["o"].as_i64());
    let target = row_ordinal(&rows[anchor_index]);
    let (Some(from), Some(target)) = (from, target) else {
        return false;
    };
    if target >= from {
        return false;
    }
    let between = stored
        .iter()
        .filter(|item| item.ordinal > target && item.ordinal < from)
        .count();
    between > 1000
}

fn detached_page_end(
    rows: &[Value],
    anchor: usize,
    end: usize,
    stored: &[StoredTurnItem],
    from: i64,
    thread_id: &str,
) -> (
    usize,
    Option<usize>,
    Option<StoredTurnItem>,
    Option<StoredTurnItem>,
) {
    let target = row_ordinal(&rows[anchor]).unwrap_or(0);
    let between: Vec<&StoredTurnItem> = stored
        .iter()
        .filter(|item| item.ordinal > target && item.ordinal < from)
        .collect();
    let lead = between.get(350).copied();
    let near = between.get(30).copied();
    let mut turns = Vec::new();
    if let Some(lead) = lead {
        for item in stored {
            if item.ordinal > target && item.ordinal <= lead.ordinal && item.user_turn {
                turns.push(item);
                if turns.len() == 17 {
                    break;
                }
            }
        }
    }
    let turn = turns.last().copied();
    let primary = if let Some(turn) = turn {
        let reach = stored
            .iter()
            .filter(|item| item.ordinal > target && item.ordinal < turn.ordinal)
            .count();
        if turns.len() == 17 || reach * 2 >= 350 {
            Some(turn)
        } else {
            lead
        }
    } else {
        lead
    };
    let boundary = primary.or(near);
    let chosen = boundary
        .map(|boundary| boundary_end(rows, thread_id, boundary).min(end))
        .unwrap_or(end);
    let retry_item = near.filter(|near| primary.is_none_or(|primary| primary.id != near.id));
    let retry = retry_item.map(|near| boundary_end(rows, thread_id, near).min(end));
    (chosen, retry, boundary.cloned(), retry_item.cloned())
}

fn history_target(row: &Value, id: &str) -> bool {
    // TypeScript finds a jump target with messageId ?? id.
    match row["item"]["messageId"].as_str() {
        Some(message) => message == id,
        None => row["item"]["id"].as_str() == Some(id) || row["sourceItemId"].as_str() == Some(id),
    }
}

fn jump_user_turn_limit(rows: &[Value], anchor: usize, end: usize) -> usize {
    if anchor >= end {
        return 40;
    }
    let turns = rows[anchor..end]
        .iter()
        .filter(|row| user_turn(&row["item"]))
        .count();
    turns + usize::from(!user_turn(&rows[anchor]["item"]))
}

#[derive(Clone)]
struct StoredTurnItem {
    id: String,
    ordinal: i64,
    user_turn: bool,
}

fn stored_turn_items(state: &AppState, thread: &str) -> Vec<StoredTurnItem> {
    let conn = state.db.conn.lock().unwrap();
    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT turn_item_id, ordinal, type, payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1 ORDER BY ordinal ASC, turn_item_id ASC",
    ) {
        if let Ok(rows) = stmt.query_map([thread], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) {
            for (id, ordinal, kind, payload) in rows.flatten() {
                let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
                let user_turn = kind == "user_message"
                    && payload["createdBy"] == "user"
                    && matches!(
                        payload["inputIntent"].as_str(),
                        Some("turn_start" | "queued_turn")
                    );
                items.push(StoredTurnItem {
                    id,
                    ordinal,
                    user_turn,
                });
            }
        }
    }
    items
}

/// Exclusive end of a page that stops at a stored boundary, including a boundary the
/// visible timeline no longer shows. Matches the TS cursor lookup by id, then ordinal.
fn boundary_end(rows: &[Value], thread_id: &str, boundary: &StoredTurnItem) -> usize {
    if let Some(index) = rows
        .iter()
        .position(|row| row["sourceThreadId"] == thread_id && row["sourceItemId"] == boundary.id)
    {
        return index;
    }
    rows.iter()
        .position(|row| {
            row["visibility"] == "local"
                && row["sourceThreadId"] == thread_id
                && row["item"]["ordinal"].as_i64().is_some_and(|ordinal| {
                    ordinal > boundary.ordinal
                        || (ordinal == boundary.ordinal
                            && row["sourceItemId"].as_str().unwrap_or_default()
                                >= boundary.id.as_str())
                })
        })
        .unwrap_or(rows.len())
}

fn foldable_turn_candidate(projection: &Value, item: &Value) -> bool {
    item["runId"].is_string()
        && run_status(projection, item) == "completed"
        && item["attemptStatus"] != "superseded"
        && matches!(
            item["type"].as_str(),
            Some("assistant_message" | "subagent" | "checkpoint")
        )
}

fn cursor_end_index(rows: &[Value], cursor: &Value) -> usize {
    let position = cursor["p"].as_u64().unwrap_or(0);
    rows.iter()
        .position(|row| {
            row["sourceItemId"] == cursor["si"] && row["sourceThreadId"] == cursor["st"]
        })
        .map(|index| index + usize::from(cursor["inclusive"] == true))
        .unwrap_or_else(|| {
            if let Some(ordinal) = cursor["o"].as_u64() {
                rows.iter()
                    .position(|row| {
                        row["visibility"] == "local"
                            && row["sourceThreadId"] == cursor["st"]
                            && row["item"]["ordinal"].as_u64().is_some_and(|value| {
                                value > ordinal
                                    || (value == ordinal
                                        && row["sourceItemId"].as_str() >= cursor["si"].as_str())
                            })
                    })
                    .unwrap_or(rows.len())
            } else if cursor["inclusive"] == true {
                rows.iter()
                    .position(|row| {
                        row["sourceThreadId"] == cursor["st"]
                            && row["item"]["ordinal"]
                                .as_u64()
                                .or_else(|| row["position"].as_u64())
                                .is_some_and(|value| value > position)
                    })
                    .unwrap_or(rows.len())
            } else {
                rows.partition_point(|row| row["position"].as_u64().unwrap_or(0) < position)
            }
        })
}

fn select_turn_fold_runs(
    rows: &[Value],
    projection: &Value,
    cursor_end: usize,
    inline_limit: usize,
    retain: Option<&str>,
    max_items: usize,
    max_turn_items: usize,
    max_user_turns: Option<usize>,
    max_raw_turns: usize,
) -> std::collections::HashSet<(String, String)> {
    let mut selected = std::collections::HashSet::new();
    if cursor_end == 0 {
        return selected;
    }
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
    let mut segments = HashMap::<(String, String), usize>::new();
    let mut groups = HashMap::<(String, String, usize, String), Vec<usize>>::new();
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
        let foldable = (run_status(projection, item) == "completed"
            || item["attemptStatus"] == "superseded")
            && work_item(item);
        if !foldable && !foldable_turn_candidate(projection, item) {
            continue;
        }
        groups
            .entry((
                source.to_owned(),
                run.to_owned(),
                *segment,
                item["attemptId"].as_str().unwrap_or_default().to_owned(),
            ))
            .or_default()
            .push(index);
    }
    let mut potentially_omitted = std::collections::HashSet::new();
    let mut foldable_turn_runs = std::collections::HashSet::<(String, String)>::new();
    for ((source, run, _, _), group) in &groups {
        let Some(start) = group
            .iter()
            .position(|index| work_item(&rows[*index]["item"]))
        else {
            continue;
        };
        let group = &group[start..];
        if group.len() <= inline_limit {
            continue;
        }
        let mut has_turn_candidate = false;
        for index in &group[1..] {
            let row = &rows[*index];
            if retain.is_none_or(|id| row["sourceItemId"] != id && row["item"]["messageId"] != id) {
                potentially_omitted.insert(*index);
            }
            if foldable_turn_candidate(projection, &row["item"]) {
                has_turn_candidate = true;
            }
        }
        if has_turn_candidate {
            foldable_turn_runs.insert((source.clone(), run.clone()));
        }
    }
    if foldable_turn_runs.is_empty() {
        return selected;
    }
    let candidates = &rows[..cursor_end.min(rows.len())];
    let mut started = std::collections::HashSet::new();
    let turn_starts: Vec<bool> = candidates
        .iter()
        .map(|row| turn_start(&row["item"], &mut started))
        .collect();
    let turn_limit = if candidates.iter().any(|row| user_turn(&row["item"])) {
        max_user_turns
    } else {
        None
    };
    let max_items = if turn_limit.is_none() {
        max_items
    } else {
        max_turn_items
    };
    let select_run =
        |row: Option<&Value>, selected: &mut std::collections::HashSet<(String, String)>| {
            let Some(row) = row else { return };
            let Some(run) = row["item"]["runId"].as_str() else {
                return;
            };
            let key = (
                row["sourceThreadId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                run.to_owned(),
            );
            if foldable_turn_runs.contains(&key) {
                selected.insert(key);
            }
        };
    select_run(rows.get(cursor_end), &mut selected);
    let mut definitely_kept = 0usize;
    let mut user_turns = 0usize;
    let mut raw_turns = 0usize;
    for index in (0..candidates.len()).rev() {
        if definitely_kept > 0
            && (definitely_kept >= max_items
                || turn_limit
                    .is_some_and(|limit| user_turns >= limit || raw_turns >= max_raw_turns))
        {
            break;
        }
        select_run(Some(&candidates[index]), &mut selected);
        if !potentially_omitted.contains(&index) {
            definitely_kept += 1;
        }
        if user_turn(&candidates[index]["item"]) {
            user_turns += 1;
        }
        if turn_starts[index] {
            raw_turns += 1;
        }
    }
    selected
}

fn history(
    projection: &Value,
    sequence: i64,
    query: &Options,
    stored: &[StoredTurnItem],
) -> Result<Value, ()> {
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
    let through = query.get("throughEntryId").map(String::as_str);
    let view = query.get("view").map(String::as_str);
    // Undo on a fork's source rolls back a run the fork still inherits. Expanding a deferred
    // turn plans that inherited run as completed again, as the TS history does.
    let restored_rows;
    let restored_projection;
    let (original, projection) = if view == Some("work") && cursor_data["dt"] == true {
        let rows = list(projection, "visibleTurnItems");
        let anchor = through.and_then(|id| rows.iter().find(|row| row["sourceItemId"] == id));
        if let Some(anchor) = anchor.filter(|row| {
            row["visibility"] == "inherited"
                && !row["item"]["runId"].is_null()
                && row["item"]["runStatus"] == "rolled_back"
        }) {
            let source = anchor["sourceThreadId"].clone();
            let run = anchor["item"]["runId"].clone();
            let mut rows = rows.to_vec();
            for row in &mut rows {
                if row["visibility"] == "inherited"
                    && row["sourceThreadId"] == source
                    && row["item"]["runId"] == run
                {
                    row["item"]["runStatus"] = json!("completed");
                }
            }
            let mut cloned = projection.clone();
            if let Some(runs) = cloned.get_mut("runs").and_then(Value::as_array_mut) {
                for item in runs {
                    if item["id"] == run && item["status"] == "rolled_back" {
                        item["status"] = json!("completed");
                    }
                }
            }
            restored_rows = rows;
            restored_projection = cloned;
            (restored_rows.as_slice(), &restored_projection)
        } else {
            (rows, projection)
        }
    } else {
        (list(projection, "visibleTurnItems"), projection)
    };
    // Deferred history folds the whole timeline before paging, as the TS history does.
    // Conversation pages still fold deferred work before paging, as the TS history does.
    let fold_first = view != Some("work") && flag(query, "deferWork");
    let whole_turn = view != Some("conversation") && flag(query, "deferTurns");
    let inline_limit = if through.is_some() && !flag(query, "detach") {
        1
    } else {
        150
    };
    let request_end = cursor_end_index(original, &cursor_data);
    let jump_turns = through.and_then(|id| {
        let anchor = original[..request_end.min(original.len())]
            .iter()
            .position(|row| history_target(row, id))?;
        Some(jump_user_turn_limit(original, anchor, request_end))
    });
    let fold_with = |cursor_end: usize, inline: usize, jump: bool, detached_policy: bool| {
        if !fold_first {
            return original.to_vec();
        }
        let keys = if whole_turn {
            let (max_items, max_turn_items, max_user_turns, max_raw) = if detached_policy {
                (500, 500, Some(20), 150)
            } else if jump {
                (4000, 4000, jump_turns, usize::MAX)
            } else {
                (150, 1000, Some(40), 300)
            };
            Some(select_turn_fold_runs(
                original,
                projection,
                cursor_end,
                inline,
                through,
                max_items,
                max_turn_items,
                max_user_turns,
                max_raw,
            ))
        } else {
            None
        };
        defer_rows(
            original,
            projection,
            whole_turn,
            through,
            inline,
            keys.as_ref(),
        )
    };
    let mut folded = fold_with(
        request_end,
        inline_limit,
        jump_turns.is_some() && !flag(query, "detach"),
        false,
    );
    let rows = original;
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

    let end = if !fold_first || end >= original.len() {
        if fold_first && end >= original.len() {
            folded.len()
        } else {
            end
        }
    } else {
        let boundary = &original[end];
        folded
            .iter()
            .position(|row| {
                row["sourceItemId"] == boundary["sourceItemId"]
                    && row["sourceThreadId"] == boundary["sourceThreadId"]
            })
            .unwrap_or_else(|| {
                let position = boundary["position"].as_u64().unwrap_or(0);
                folded
                    .iter()
                    .position(|row| row["position"].as_u64().unwrap_or(0) >= position)
                    .unwrap_or(folded.len())
            })
    };
    let rows_snapshot = folded.clone();
    let rows = rows_snapshot.as_slice();
    let anchor = through.and_then(|id| {
        rows[..end].iter().position(|row| {
            if flag(query, "detach") {
                row["sourceItemId"] == id || row["item"]["messageId"] == id
            } else {
                history_target(row, id)
            }
        })
    });
    let mut detached = false;
    let mut end = end;
    let start = if view == Some("work") {
        anchor.ok_or(())?
    } else if let Some(anchor_index) = anchor.filter(|_| flag(query, "detach")).filter(|_| {
        detached_jump_applies(
            projection,
            projection["thread"]["id"].as_str().unwrap_or_default(),
            &cursor_data,
            rows,
            end,
            through,
            stored,
        )
    }) {
        let from = cursor_data["si"]
            .as_str()
            .and_then(|id| stored.iter().find(|item| item.id == id))
            .map(|item| item.ordinal)
            .or_else(|| cursor_data["o"].as_i64())
            .unwrap_or(i64::MAX);
        let thread_id = projection["thread"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let (page_end, retry, primary_item, near_item) =
            detached_page_end(rows, anchor_index, end, stored, from, &thread_id);
        let mut chosen = page_end;
        let boundary_cursor = |item: &StoredTurnItem| {
            json!({
                "v": 1,
                "seq": 0,
                "st": thread_id,
                "si": item.id,
                "p": 0,
                "o": item.ordinal,
            })
        };
        if fold_first && whole_turn {
            if let Some(item) = primary_item.as_ref().or(near_item.as_ref()) {
                let cursor = boundary_cursor(item);
                folded = fold_with(cursor_end_index(original, &cursor), 150, false, true);
            }
        }
        let detached_rows = folded.clone();
        let rows = detached_rows.as_slice();
        let anchor_index = through
            .and_then(|id| {
                rows.iter()
                    .position(|row| row["sourceItemId"] == id || row["item"]["messageId"] == id)
            })
            .unwrap_or(anchor_index);
        let (page_end, retry, _, _) =
            detached_page_end(rows, anchor_index, rows.len(), stored, from, &thread_id);
        let mut chosen = page_end;
        let mut start = row_window(&rows[..chosen], 500, 500, 20, 150, false, 1_048_576);
        if start > anchor_index {
            if let Some(near) = retry {
                chosen = near.min(rows.len());
                if fold_first && whole_turn {
                    if let Some(item) = near_item.as_ref() {
                        let cursor = boundary_cursor(item);
                        folded = fold_with(cursor_end_index(original, &cursor), 150, false, true);
                    }
                }
                let retry_rows = folded.clone();
                let rows = retry_rows.as_slice();
                let anchor_index = through
                    .and_then(|id| {
                        rows.iter().position(|row| {
                            row["sourceItemId"] == id || row["item"]["messageId"] == id
                        })
                    })
                    .unwrap_or(anchor_index);
                chosen =
                    detached_page_end(rows, anchor_index, rows.len(), stored, from, &thread_id)
                        .1
                        .unwrap_or(chosen)
                        .min(rows.len());
                start = row_window(&rows[..chosen], 500, 500, 20, 150, false, 1_048_576);
            }
        }
        if start > anchor_index {
            // Neither detached boundary reached the target, so the normal page is used.
            folded = fold_with(request_end, inline_limit, jump_turns.is_some(), false);
            let fallback_rows = folded.clone();
            let rows = fallback_rows.as_slice();
            let fallback_end = cursor_end_index(original, &cursor_data);
            end = if !fold_first || fallback_end >= original.len() {
                if fold_first && fallback_end >= original.len() {
                    rows.len()
                } else {
                    fallback_end
                }
            } else {
                let boundary = &original[fallback_end];
                rows.iter()
                    .position(|row| {
                        row["sourceItemId"] == boundary["sourceItemId"]
                            && row["sourceThreadId"] == boundary["sourceThreadId"]
                    })
                    .unwrap_or_else(|| {
                        let position = boundary["position"].as_u64().unwrap_or(0);
                        rows.iter()
                            .position(|row| row["position"].as_u64().unwrap_or(0) >= position)
                            .unwrap_or(rows.len())
                    })
            };
            let anchor =
                through.and_then(|id| rows[..end].iter().position(|row| history_target(row, id)));
            if let Some(anchor_index) = anchor {
                let turns = jump_user_turn_limit(rows, anchor_index, end);
                start = row_window(
                    &rows[..end],
                    4000,
                    4000,
                    turns,
                    usize::MAX,
                    false,
                    8_388_608,
                );
            }
            detached = false;
        } else {
            detached = chosen < end;
            end = chosen;
        }
        start
    } else if let Some(anchor_index) = anchor {
        let turns = jump_user_turn_limit(rows, anchor_index, end);
        row_window(
            &rows[..end],
            4000,
            4000,
            turns,
            usize::MAX,
            false,
            8_388_608,
        )
    } else {
        row_window(&rows[..end], 150, 1000, 40, 300, true, 2_097_152)
    };
    let final_rows = folded.clone();
    let rows = final_rows.as_slice();
    let next = if start > 0 && view != Some("work") {
        rows.get(start).map(|row| cursor(row, sequence))
    } else {
        None
    };
    let expanded = if view == Some("work") && cursor_data["dt"] == true {
        match deferred_turn_group(rows, projection, start, Some(cursor_data["ds"] != false)) {
            Some(group) => Some(group),
            None => return Err(()),
        }
    } else {
        None
    };
    let items: Vec<_> = rows[start..end]
        .iter()
        .enumerate()
        .filter(|(offset, row)| match view {
            Some("conversation") => {
                let has_user_turns = rows[..end].iter().any(|row| user_turn(&row["item"]));
                !has_user_turns || conversation(&row["item"])
            }
            Some("work") => {
                let item = &row["item"];
                let first = &rows[start];
                if cursor_data["dt"] == true {
                    expanded
                        .as_ref()
                        .is_some_and(|group| group.contains(&(start + offset)))
                } else {
                    row["sourceThreadId"] == first["sourceThreadId"]
                        && item["runId"] == first["item"]["runId"]
                        && item["attemptId"] == first["item"]["attemptId"]
                        && work_item(item)
                }
            }
            _ => true,
        })
        .map(|(_, row)| row)
        .cloned()
        .collect();
    // A page whose interrupt result lost its request carries that request first, as the TS
    // history page does, except when the page expands deferred work.
    let thread_id = projection["thread"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut items = items;
    if view != Some("work") {
        let mut runs: std::collections::HashSet<String> = items
            .iter()
            .filter(|row| row["item"]["type"] == "run_interrupt_result")
            .filter_map(|row| row["item"]["runId"].as_str().map(str::to_owned))
            .collect();
        for row in &items {
            if row["item"]["type"] == "run_interrupt_request" {
                if let Some(run) = row["item"]["runId"].as_str() {
                    runs.remove(run);
                }
            }
        }
        if !runs.is_empty() {
            let mut requests: Vec<Value> = list(projection, "visibleTurnItems")
                .iter()
                .filter(|row| {
                    row["visibility"] == "local"
                        && row["item"]["type"] == "run_interrupt_request"
                        && row["item"]["status"] != "cancelled"
                        && row["item"]["runId"]
                            .as_str()
                            .is_some_and(|run| runs.contains(run))
                })
                .cloned()
                .collect();
            requests.extend(items);
            items = requests;
        }
    }
    for (position, row) in items.iter_mut().enumerate() {
        if row["position"] != json!(position) {
            row["position"] = json!(position);
        }
    }
    let deferred_turn_work = view == Some("work") && cursor_data["dt"] == true;
    let messages: Vec<_> = if deferred_turn_work {
        list(projection, "messages")
            .iter()
            .filter(|message| {
                items.iter().any(|row| {
                    row["item"]["type"] == "assistant_message"
                        && row["sourceThreadId"] == thread_id.as_str()
                        && row["item"]["messageId"] == message["id"]
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let subagents: Vec<_> = list(projection, "subagents")
        .iter()
        .filter(|subagent| {
            items.iter().any(|row| {
                row["item"]["type"] == "subagent"
                    && row["sourceThreadId"] == thread_id.as_str()
                    && row["item"]["subagentId"] == subagent["id"]
            })
        })
        .collect();
    let mut result = json!({
        "snapshotSequence":sequence, "items":items, "nextCursor":next, "hasMoreHistory":next.is_some(),
    });
    if !messages.is_empty() {
        result["messages"] = json!(messages);
    }
    if !subagents.is_empty() {
        result["subagents"] = json!(subagents);
    }
    if detached {
        result["detached"] = json!(true);
    }
    if view == Some("work") && cursor_data["dt"] == true {
        result["deferredTurn"] = json!(true);
    }
    let human = |item: &Value| item["type"] == "user_message" && item["createdBy"] == "user";
    let page_rows: Vec<&Value> = rows[start..end].iter().collect();
    let page_has_user_turn = page_rows.iter().any(|row| user_turn(&row["item"]));
    if view != Some("work") && start > 0 && !page_has_user_turn {
        let human_steer = page_rows.iter().any(|row| human(&row["item"]));
        let earlier = if human_steer {
            rows[..start].iter().any(|row| user_turn(&row["item"]))
        } else {
            rows[..start]
                .iter()
                .any(|row| user_turn(&row["item"]) || human(&row["item"]))
        };
        if earlier {
            result["hasEarlierUserMessage"] = json!(true);
        }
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
        let result = history(&json!({"visibleTurnItems":rows}), 12, &query, &[]).unwrap();
        // Without a user turn before the page end, the TS conversation view keeps work rows.
        let mut expected = rows[0].clone();
        expected["position"] = json!(0);
        let mut reasoning = rows[1].clone();
        reasoning["position"] = json!(1);
        assert_eq!(result["items"], json!([expected, reasoning]));
        assert_eq!(result["snapshotSequence"], 12);
        assert!(history(
            &json!({}),
            12,
            &HashMap::from([("cursor".into(), "%%%".into())]),
            &[],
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
            &[],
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
