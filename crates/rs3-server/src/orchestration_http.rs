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

fn defer_rows(
    rows: &[Value],
    projection: &Value,
    whole_turn: bool,
    retain: Option<&str>,
) -> Vec<Value> {
    let mut groups = HashMap::<(String, String, usize, String), Vec<usize>>::new();
    let mut segments = HashMap::<(&str, &str), usize>::new();
    let mut terminal = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let run = row["item"]["runId"].as_str();
        if let Some(run) = run.filter(|_| {
            row["item"]["type"] == "assistant_message" && row["item"]["streaming"] != true
        }) {
            terminal.insert(
                (row["sourceThreadId"].as_str().unwrap_or_default(), run),
                index,
            );
        }
    }
    for (index, row) in rows.iter().enumerate() {
        let item = &row["item"];
        let Some(run) = item["runId"].as_str() else {
            continue;
        };
        let source = row["sourceThreadId"].as_str().unwrap_or_default();
        let segment = segments.entry((source, run)).or_default();
        if item["type"] == "user_message" {
            *segment += 1;
        }
        let status = list(projection, "runs")
            .iter()
            .find(|row| row["id"] == run)
            .map(|row| &row["status"])
            .unwrap_or(&item["runStatus"]);
        let safe_to_fold = status == "completed" || item["attemptStatus"] == "superseded";
        if !safe_to_fold {
            continue;
        }
        let completed_content = whole_turn
            && terminal
                .get(&(source, run))
                .is_some_and(|last| index < *last)
            && ((item["type"] == "assistant_message"
                && item["status"] == "completed"
                && item["streaming"] != true
                && item["delivery"] != "async"
                && list(item, "attachments").is_empty())
                || (item["type"] == "subagent"
                    && item["isWorkflowSubagent"] != true
                    && matches!(
                        item["status"].as_str(),
                        Some("completed" | "interrupted" | "cancelled" | "failed")
                    ))
                || item["type"] == "checkpoint");
        if work_item(item) || completed_content {
            groups
                .entry((
                    source.into(),
                    run.into(),
                    *segment,
                    item["attemptId"].as_str().unwrap_or_default().into(),
                ))
                .or_default()
                .push(index);
        }
    }
    let mut omitted = std::collections::HashSet::new();
    let mut anchors = HashMap::new();
    for group in groups.into_values() {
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
        if turns {
            marker["deferredTurn"] = json!(true);
        }
        folded["item"]["deferredWork"] = marker;
        anchors.insert(first, folded);
        for index in &group[1..] {
            if retain.is_some_and(|id| {
                rows[*index]["sourceItemId"] == id || rows[*index]["item"]["messageId"] == id
            }) {
                continue;
            }
            omitted.insert(*index);
        }
    }
    rows.iter()
        .enumerate()
        .filter(|(index, _)| !omitted.contains(index))
        .map(|(index, row)| anchors.remove(&index).unwrap_or_else(|| row.clone()))
        .collect()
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
