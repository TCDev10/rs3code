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
    let snapshot_sequence = state.db.max_sequence();
    if query
        .get("resumeFrom")
        .and_then(|value| value.parse::<i64>().ok())
        == Some(snapshot_sequence)
    {
        return Json(json!({"resumable":true})).into_response();
    }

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
    let mut snapshot = json!({"schemaVersion":2,"snapshotSequence":snapshot_sequence,
        "threads":threads,"archivedThreads":[],"projects":state.db.projects()});
    if !older.is_null() {
        snapshot["olderSettled"] = older;
    }
    Json(snapshot).into_response()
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
    let Some(projection) = state.db.thread_projection(&thread) else {
        return missing_thread();
    };
    let sequence = state.db.max_sequence();
    match view.as_str() {
        "transcript" => {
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
        "bounded" => bounded(projection, sequence, &headers),
        "history" => match history(&projection, sequence, &query) {
            Ok(page) => Json(page).into_response(),
            Err(()) => error(
                StatusCode::BAD_REQUEST,
                "EnvironmentRequestInvalidError",
                "invalid_history_cursor",
            ),
        },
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

fn row_window(
    items: &[Value],
    max_items: usize,
    max_with_turn: usize,
    max_turns: usize,
    bytes: usize,
) -> usize {
    let mut size = 0;
    let mut turns = 0;
    let mut start = items.len();
    for row in items.iter().rev().take(max_with_turn) {
        if row["item"]["type"] == "user_message" && row["item"]["inputIntent"] != "steer" {
            if turns == max_turns {
                break;
            }
            turns += 1;
        }
        size += row.to_string().len();
        if size > bytes && start < items.len() {
            break;
        }
        start -= 1;
    }
    if turns == 0 {
        start.max(items.len().saturating_sub(max_items))
    } else {
        start
    }
}

fn bounded(mut projection: Value, sequence: i64, headers: &HeaderMap) -> Response {
    let items = list(&projection, "visibleTurnItems");
    let start = row_window(items, 75, 500, 10, 1_048_576);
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
    let window = items[start..].to_vec();
    projection["turnItems"] = json!(window
        .iter()
        .filter(|row| row["visibility"] == "local")
        .map(|row| &row["item"])
        .collect::<Vec<_>>());
    projection["visibleTurnItems"] = json!(window);
    let body = json!({
        "snapshotSequence":sequence, "projection":projection, "historyCursor":next,
        "hasMoreHistory":start > 0, "latestLocalTurnOrdinal":ordinal,
    })
    .to_string();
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
            rows.partition_point(|row| row["position"].as_u64().unwrap_or(0) < position)
        });
    let through = query.get("throughEntryId");
    let targeted = through.is_some_and(|id| {
        rows[..end].iter().any(|row| {
            row["sourceItemId"] == id.as_str() || row["item"]["messageId"] == id.as_str()
        })
    });
    let start = if targeted {
        row_window(&rows[..end], 4000, 4000, usize::MAX, 8_388_608)
    } else {
        row_window(&rows[..end], 150, 1000, 40, 2_097_152)
    };
    let next = if start > 0 {
        rows.get(start).map(|row| cursor(row, sequence))
    } else {
        None
    };
    let view = query.get("view").map(String::as_str);
    let items: Vec<_> = rows[start..end]
        .iter()
        .filter(|row| {
            let work = matches!(
                row["item"]["type"].as_str(),
                Some("command_execution" | "reasoning" | "file_change" | "dynamic_tool")
            );
            match view {
                Some("conversation") => !work,
                Some("work") => work,
                _ => true,
            }
        })
        .collect();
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
    Ok(json!({
        "snapshotSequence":sequence, "items":items, "nextCursor":next, "hasMoreHistory":start > 0,
        "messages":messages, "subagents":subagents,
    }))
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
}
