//! Workflow RPCs: lists, questions, definitions.

use crate::integrations::{fail_tagged, now_iso, setting_bool, workflows_dir, RpcError};
use crate::rpc::{self, Out, ReqId};
use crate::state::AppState;
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

const OFF: &str = "Workflows are off on this server. Turn them on in its Settings → Labs → Workflows, or without a desktop, set \"workflowsEnabled\": true in userdata/settings.json in its T3 home (~/.t3 by default).";

fn off_error() -> RpcError {
    fail_tagged("WorkflowRequestError", json!({ "message": OFF }))
}

fn request_error(message: impl Into<String>) -> RpcError {
    fail_tagged("WorkflowRequestError", json!({ "message": message.into() }))
}

fn enabled(state: &AppState) -> bool {
    setting_bool(state, "workflowsEnabled")
}

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let tags: String = row.get::<_, String>(16).unwrap_or_else(|_| "[]".into());
    let result_json: Option<String> = row.get(6)?;
    let mut run = json!({
        "runId": row.get::<_, String>(0)?,
        "workflow": row.get::<_, String>(1)?,
        "version": row.get::<_, i64>(2)?,
        "title": row.get::<_, String>(3)?,
        "status": row.get::<_, String>(4)?,
        "detail": row.get::<_, Option<String>>(5)?,
        "result": result_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
        "pauses": row.get::<_, i64>(7)?,
        "retired": false,
        "resumesAt": Value::Null,
        "parentRunId": row.get::<_, Option<String>>(8)?,
        "parentStep": row.get::<_, Option<String>>(9)?,
        "startedAt": row.get::<_, String>(10)?,
        "updatedAt": row.get::<_, String>(11)?,
        "endedAt": row.get::<_, Option<String>>(12)?,
    });
    let parsed_tags: Vec<String> = serde_json::from_str(&tags).unwrap_or_default();
    if !parsed_tags.is_empty() {
        run["tags"] = json!(parsed_tags);
    }
    if let Ok(Some(kind)) = row.get::<_, Option<String>>(17) {
        run["subject"] = json!({
            "kind": kind,
            "key": row.get::<_, Option<String>>(18)?.unwrap_or_default(),
            "address": row.get::<_, Option<String>>(20)?.and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(json!({})),
            "title": "",
            "url": row.get::<_, Option<String>>(19)?,
        });
    }
    Ok(run)
}

fn list_runs(state: &AppState) -> Vec<Value> {
    state
        .db
        .with_conn(|conn| -> Result<Vec<Value>, String> {
            let mut stmt = conn
                .prepare(
                    "SELECT run_id, workflow, version, title, status, detail, result_json, pauses, parent_run_id, parent_wait, started_at, updated_at, ended_at, engine_tag, idempotency_key, held, tags_json, subject_kind, subject_key, subject_url, subject_json
                     FROM workflow_runs WHERE status != 'skipped' ORDER BY started_at DESC LIMIT 500",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], run_from_row).map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
        .unwrap_or_default()
}

fn questions(state: &AppState) -> Vec<Value> {
    state
        .db
        .with_conn(|conn| -> Result<Vec<Value>, String> {
            let mut stmt = conn
                .prepare(
                    "SELECT run_id, name, request_json, opened_at FROM workflow_waits WHERE signalled_at IS NULL AND request_json IS NOT NULL",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    let request: Option<String> = r.get(2)?;
                    Ok(json!({
                        "runId": r.get::<_, String>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "request": request.and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(json!({})),
                        "askedAt": r.get::<_, String>(3)?,
                        "thread": Value::Null,
                    }))
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
        .unwrap_or_default()
}

fn summaries(state: &AppState) -> Vec<Value> {
    let files = definition_files(state);
    let mut out = Vec::new();
    for file in files
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        for tag in file
            .get("workflows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if let Some(text) = tag.as_str() {
                let (name, version) = text.split_once('@').unwrap_or((text, "1"));
                out.push(json!({
                    "name": name,
                    "version": version.parse::<i64>().unwrap_or(1),
                    "triggers": [],
                }));
            }
        }
    }
    out
}

fn snapshot(state: &AppState) -> Value {
    if !enabled(state) {
        return json!({ "workflows": [], "runs": [], "questions": [] });
    }
    json!({
        "workflows": summaries(state),
        "runs": list_runs(state),
        "questions": questions(state),
        "definition": {
            "revision": 1,
            "problem": definition_files(state).get("problems").and_then(Value::as_array).and_then(|p| p.first()).and_then(|p| p.get("message")).cloned().unwrap_or(Value::Null),
        }
    })
}

fn counts_value(state: &AppState) -> Value {
    if !enabled(state) {
        return json!({ "needsYou": 0, "active": 0, "total": 0 });
    }
    state
        .db
        .with_conn(|conn| -> Result<Value, String> {
            let questions: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM workflow_waits WHERE request_json IS NOT NULL AND signalled_at IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let paused: i64 = conn
                .query_row("SELECT COUNT(*) FROM workflow_runs WHERE status = 'paused'", [], |r| r.get(0))
                .unwrap_or(0);
            let active: i64 = conn
                .query_row("SELECT COUNT(*) FROM workflow_runs WHERE ended_at IS NULL", [], |r| r.get(0))
                .unwrap_or(0);
            let total: i64 = conn
                .query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
                .unwrap_or(0);
            Ok(json!({ "needsYou": questions + paused, "active": active, "total": total }))
        })
        .unwrap_or_else(|_| json!({ "needsYou": 0, "active": 0, "total": 0 }))
}

fn changed_list(
    previous: &[Value],
    next: &[Value],
    key: &dyn Fn(&Value) -> String,
) -> (Vec<Value>, Vec<String>) {
    let mut prev = std::collections::HashMap::new();
    for item in previous {
        prev.insert(key(item), item);
    }
    let mut changed = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in next {
        let id = key(item);
        seen.insert(id.clone());
        if prev.get(&id) != Some(&item) {
            changed.push(item.clone());
        }
    }
    let removed = previous
        .iter()
        .map(key)
        .filter(|id| !seen.contains(id))
        .collect();
    (changed, removed)
}

pub fn subscribe(
    state: Arc<AppState>,
    tx: mpsc::UnboundedSender<Out>,
    streams: &mut std::collections::HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    payload: Value,
) {
    let first = snapshot(&state);
    let _ = tx.send(rpc::chunk(&id, vec![first.clone()]));
    let changes = payload.get("changes").and_then(Value::as_bool) == Some(true);
    let mut ticks = state.integrations.changes.subscribe();
    let id_for_task = id.clone();
    let handle = tokio::spawn(async move {
        let mut last = first;
        loop {
            match ticks.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let next = snapshot(&state);
                    if next != last {
                        let frame = if changes {
                            let last_runs = last
                                .get("runs")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let next_runs = next
                                .get("runs")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let last_questions = last
                                .get("questions")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let next_questions = next
                                .get("questions")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let (runs, removed) = changed_list(&last_runs, &next_runs, &|run| {
                                run.get("runId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string()
                            });
                            let (questions, closed_ids) =
                                changed_list(&last_questions, &next_questions, &|question| {
                                    format!(
                                        "{}\0{}",
                                        question.get("runId").and_then(Value::as_str).unwrap_or(""),
                                        question.get("name").and_then(Value::as_str).unwrap_or("")
                                    )
                                });
                            let closed = closed_ids
                                .into_iter()
                                .filter_map(|id| {
                                    let (run_id, name) = id.split_once('\0')?;
                                    Some(json!({ "runId": run_id, "name": name }))
                                })
                                .collect::<Vec<_>>();
                            json!({
                                "_tag": "changed",
                                "runs": runs,
                                "removed": removed,
                                "questions": questions,
                                "closed": closed,
                            })
                        } else {
                            next.clone()
                        };
                        if tx.send(rpc::chunk(&id_for_task, vec![frame])).is_err() {
                            break;
                        }
                        last = next;
                    }
                }
                Err(_) => break,
            }
        }
    });
    streams.insert(id, handle);
}

pub fn counts(
    state: Arc<AppState>,
    tx: mpsc::UnboundedSender<Out>,
    streams: &mut std::collections::HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
) {
    let first = counts_value(&state);
    let _ = tx.send(rpc::chunk(&id, vec![first.clone()]));
    let mut ticks = state.integrations.changes.subscribe();
    let id_for_task = id.clone();
    let handle = tokio::spawn(async move {
        let mut last = first;
        loop {
            match ticks.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let next = counts_value(&state);
                    if next != last {
                        if tx
                            .send(rpc::chunk(&id_for_task, vec![next.clone()]))
                            .is_err()
                        {
                            break;
                        }
                        last = next;
                    }
                }
                Err(_) => break,
            }
        }
    });
    streams.insert(id, handle);
}

pub fn get(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let run_id = input.get("runId").and_then(Value::as_str).unwrap_or("");
    let run = list_runs(state)
        .into_iter()
        .find(|r| r.get("runId").and_then(Value::as_str) == Some(run_id))
        .or_else(|| {
            state.db.with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT run_id, workflow, version, title, status, detail, result_json, pauses, parent_run_id, parent_wait, started_at, updated_at, ended_at, engine_tag, idempotency_key, held, tags_json, subject_kind, subject_key, subject_url, subject_json FROM workflow_runs WHERE run_id = ?1",
                    )
                    .map_err(|e| e.to_string())?;
                stmt.query_row(params![run_id], run_from_row).map_err(|e| e.to_string())
            }).ok()
        })
        .ok_or_else(|| request_error(format!("Workflow run {run_id} was not found.")))?;
    let steps = state
        .db
        .with_conn(|conn| -> Result<Vec<Value>, String> {
            let mut stmt = conn
                .prepare(
                    "SELECT name, kind, status, attempts, detail, thread_id, environment_id, result_json, said, started_at, ended_at FROM workflow_steps WHERE run_id = ?1 ORDER BY started_at",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![run_id], |r| {
                    let result: Option<String> = r.get(7)?;
                    Ok(json!({
                        "name": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "status": r.get::<_, String>(2)?,
                        "attempts": r.get::<_, i64>(3)?,
                        "detail": r.get::<_, Option<String>>(4)?,
                        "threadId": r.get::<_, Option<String>>(5)?,
                        "environmentId": r.get::<_, Option<String>>(6)?,
                        "result": result.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                        "said": r.get::<_, Option<String>>(8)?,
                        "startedAt": r.get::<_, String>(9)?,
                        "endedAt": r.get::<_, Option<String>>(10)?,
                    }))
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let references = state
        .db
        .with_conn(|conn| -> Result<Vec<Value>, String> {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, key, address_json, title, url, state, steps_json, origin FROM workflow_run_references WHERE run_id = ?1",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![run_id], |r| {
                    let address: String = r.get(2)?;
                    let steps: String = r.get(6)?;
                    Ok(json!({
                        "kind": r.get::<_, String>(0)?,
                        "key": r.get::<_, String>(1)?,
                        "address": serde_json::from_str::<Value>(&address).unwrap_or(json!({})),
                        "title": r.get::<_, String>(3)?,
                        "url": r.get::<_, Option<String>>(4)?,
                        "state": r.get::<_, Option<String>>(5)?,
                        "steps": serde_json::from_str::<Value>(&steps).unwrap_or(json!([])),
                        "origin": r.get::<_, String>(7)?,
                    }))
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let open: Vec<Value> = questions(state)
        .into_iter()
        .filter(|q| q.get("runId").and_then(Value::as_str) == Some(run_id))
        .collect();
    let children: Vec<Value> = list_runs(state)
        .into_iter()
        .filter(|r| r.get("parentRunId").and_then(Value::as_str) == Some(run_id))
        .collect();
    Ok(json!({
        "run": run,
        "steps": steps,
        "references": references,
        "questions": open,
        "children": children,
    }))
}

pub fn about(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let subject = input.get("subject").and_then(Value::as_str).unwrap_or("");
    let runs: Vec<Value> = list_runs(state)
        .into_iter()
        .filter(|run| {
            run.pointer("/subject/url").and_then(Value::as_str) == Some(subject)
                || run.pointer("/subject/key").and_then(Value::as_str) == Some(subject)
        })
        .take(500)
        .collect();
    let ids: Vec<String> = runs
        .iter()
        .filter_map(|r| r.get("runId").and_then(Value::as_str).map(str::to_string))
        .collect();
    let qs: Vec<Value> = questions(state)
        .into_iter()
        .filter(|q| {
            q.get("runId")
                .and_then(Value::as_str)
                .map(|id| ids.iter().any(|x| x == id))
                .unwrap_or(false)
        })
        .collect();
    Ok(json!({ "runs": runs, "questions": qs }))
}

pub fn answer(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let run_id = input.get("runId").and_then(Value::as_str).unwrap_or("");
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    let choice = input.get("choice").and_then(Value::as_str).unwrap_or("");
    let reason = input.get("reason").and_then(Value::as_str);
    let woke = json!({ "choice": choice, "reason": reason });
    let updated = state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE workflow_waits SET signalled_at = ?3, woke_json = ?4 WHERE run_id = ?1 AND name = ?2 AND signalled_at IS NULL",
                params![run_id, name, now_iso(), woke.to_string()],
            )
            .map_err(|e| e.to_string())
        })
        .map_err(|e| request_error(e))?;
    if updated == 0 {
        return Err(request_error(format!(
            "Workflow run {run_id} has no open question named {name}."
        )));
    }
    let _ = state.db.with_conn(|conn| {
        conn.execute(
            "UPDATE workflow_runs SET status = 'running', detail = NULL, updated_at = ?2 WHERE run_id = ?1 AND status = 'waiting'",
            params![run_id, now_iso()],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    });
    let _ = state.integrations.changes.send(());
    Ok(Value::Null)
}

pub fn resume(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let run_id = input.get("runId").and_then(Value::as_str).unwrap_or("");
    let n = state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET status = 'running', detail = NULL, updated_at = ?2 WHERE run_id = ?1 AND status = 'paused'",
                params![run_id, now_iso()],
            )
            .map_err(|e| e.to_string())
        })
        .map_err(|e| request_error(e))?;
    if n == 0 {
        return Err(request_error(format!(
            "Workflow run {run_id} was not found."
        )));
    }
    let _ = state.integrations.changes.send(());
    Ok(Value::Null)
}

pub fn cancel(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let run_id = input.get("runId").and_then(Value::as_str).unwrap_or("");
    let reason = input.get("reason").and_then(Value::as_str);
    let n = state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET status = 'cancelled', detail = ?2, ended_at = ?3, updated_at = ?3 WHERE run_id = ?1 AND status IN ('running','waiting','paused')",
                params![run_id, reason, now_iso()],
            )
            .map_err(|e| e.to_string())
        })
        .map_err(|e| request_error(e))?;
    if n == 0 {
        return Err(request_error(format!(
            "Workflow run {run_id} was not found."
        )));
    }
    let _ = state.integrations.changes.send(());
    Ok(Value::Null)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    if !(name.ends_with(".ts")
        || name.ends_with(".mts")
        || name.ends_with(".js")
        || name.ends_with(".mjs"))
    {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn parse_workflows(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = source;
    while let Some(idx) = rest.find("workflow(") {
        rest = &rest[idx + 9..];
        let trimmed = rest.trim_start();
        let quote = trimmed.chars().next();
        if quote != Some('"') && quote != Some('\'') {
            continue;
        }
        let q = quote.unwrap();
        if let Some(end) = trimmed[1..].find(q) {
            let name = &trimmed[1..1 + end];
            let after = &trimmed[1 + end + 1..];
            let version = after
                .find("version:")
                .and_then(|i| {
                    after[i + 8..]
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse::<i64>()
                        .ok()
                })
                .unwrap_or(1);
            out.push(format!("{name}@{version}"));
        }
    }
    out
}

fn definition_files(state: &AppState) -> Value {
    let dir = workflows_dir(state);
    let _ = std::fs::create_dir_all(&dir);
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_name(&name) {
                continue;
            }
            let source = std::fs::read_to_string(entry.path()).unwrap_or_default();
            files.push(json!({
                "name": name,
                "source": source,
                "workflows": parse_workflows(&source),
                "problems": [],
            }));
        }
    }
    files.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    json!({
        "directory": dir.to_string_lossy(),
        "single": false,
        "files": files,
        "problems": [],
        "revision": 1,
        "problem": null,
    })
}

pub fn get_definition(state: &AppState) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Ok(json!({
            "directory": workflows_dir(state).to_string_lossy(),
            "single": false,
            "files": [],
            "problems": [{ "message": OFF }],
            "revision": 0,
            "problem": null,
        }));
    }
    Ok(definition_files(state))
}

pub fn save_definition(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Ok(json!({ "changed": false, "problems": [{ "message": OFF }] }));
    }
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    let source = input.get("source").and_then(Value::as_str).unwrap_or("");
    if !valid_name(name) {
        return Ok(json!({
            "changed": false,
            "problems": [{ "message": "Name the file with letters, digits, dashes, underscores and dots, ending in .ts: for example release.ts." }],
        }));
    }
    let dir = workflows_dir(state);
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::write(dir.join(name), source).is_err() {
        return Ok(
            json!({ "changed": false, "problems": [{ "message": format!("Could not write {name}.") }] }),
        );
    }
    let _ = state.integrations.changes.send(());
    Ok(json!({ "changed": true, "problems": [] }))
}

pub fn delete_definition(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Ok(json!({ "changed": false, "problems": [{ "message": OFF }] }));
    }
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_name(name) {
        return Ok(
            json!({ "changed": false, "problems": [{ "message": "That file name is not valid." }] }),
        );
    }
    let path = workflows_dir(state).join(name);
    if std::fs::remove_file(path).is_err() {
        return Ok(
            json!({ "changed": false, "problems": [{ "message": format!("Could not delete {name}.") }] }),
        );
    }
    let _ = state.integrations.changes.send(());
    Ok(json!({ "changed": true, "problems": [] }))
}

/// Starts a workflow run by executing its `.ts` definition through a Node JS worker
/// (`--experimental-strip-types`), persisting status, result, and waits back to SQLite.
pub fn start_run(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !enabled(state) {
        return Err(off_error());
    }
    let workflow = input
        .get("workflow")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| request_error("workflow is required"))?;
    let file_name = input
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_name(s));
    let title = input
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(workflow);
    let version = input.get("version").and_then(Value::as_i64).unwrap_or(1);
    let payload = input.get("payload").cloned().unwrap_or_else(|| json!({}));
    let run_id = input
        .get("runId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("wfrun:{}", uuid::Uuid::new_v4()));
    let idempotency_key = input
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| run_id.clone());
    let now = now_iso();
    let dir = workflows_dir(state);
    let resolved_path = if let Some(name) = file_name {
        let p = dir.join(name);
        if p.is_file() { Some(p) } else { None }
    } else {
        let mut found = None;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !valid_name(&name) {
                    continue;
                }
                let src = std::fs::read_to_string(entry.path()).unwrap_or_default();
                if parse_workflows(&src)
                    .iter()
                    .any(|tag| tag.starts_with(&format!("{workflow}@")) || tag == workflow)
                {
                    found = Some(entry.path());
                    break;
                }
            }
        }
        found
    };
    let Some(script_path) = resolved_path else {
        return Err(request_error(format!("Workflow '{workflow}' not found.")));
    };

    state
        .db
        .with_conn(|conn| -> Result<(), String> {
            conn.execute(
                "INSERT INTO workflow_runs (run_id, workflow, version, engine_tag, idempotency_key, title, status, pauses, started_at, updated_at)
                 VALUES (?1, ?2, ?3, 'node-js', ?4, ?5, 'running', 0, ?6, ?6)",
                params![run_id, workflow, version, idempotency_key, title, now],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .map_err(request_error)?;
    let _ = state.integrations.changes.send(());

    let outcome = execute_workflow_js(&script_path, workflow, &payload);
    let finished = now_iso();
    match outcome {
        Ok(res) => {
            let status = res
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "completed" | "waiting" | "paused" | "failed"))
                .unwrap_or("completed");
            let detail = res.get("detail").and_then(Value::as_str);
            let result_json = res
                .get("result")
                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "null".into()));
            let ended_at = if matches!(status, "completed" | "failed") {
                Some(finished.as_str())
            } else {
                None
            };
            let _ = state.db.with_conn(|conn| -> Result<(), String> {
                conn.execute(
                    "UPDATE workflow_runs SET status = ?2, detail = ?3, result_json = ?4, ended_at = ?5, updated_at = ?6 WHERE run_id = ?1",
                    params![run_id, status, detail, result_json, ended_at, finished],
                )
                .map_err(|e| e.to_string())?;
                if let Some(waits) = res.get("waits").and_then(Value::as_array) {
                    for wait in waits {
                        if let Some(name) = wait.get("name").and_then(Value::as_str) {
                            let req_json = wait
                                .get("request")
                                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()));
                            let _ = conn.execute(
                                "INSERT OR REPLACE INTO workflow_waits (run_id, name, request_json, opened_at) VALUES (?1, ?2, ?3, ?4)",
                                params![run_id, name, req_json, finished],
                            );
                        }
                    }
                }
                Ok(())
            });
        }
        Err(err) => {
            let _ = state.db.with_conn(|conn| -> Result<(), String> {
                conn.execute(
                    "UPDATE workflow_runs SET status = 'failed', detail = ?2, ended_at = ?3, updated_at = ?3 WHERE run_id = ?1",
                    params![run_id, err, finished],
                )
                .map_err(|e| e.to_string())?;
                Ok(())
            });
        }
    }
    let _ = state.integrations.changes.send(());
    get(state, &json!({ "runId": run_id }))
}

fn execute_workflow_js(
    script_path: &std::path::Path,
    workflow: &str,
    payload: &Value,
) -> Result<Value, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let path_str = script_path.to_string_lossy();
    let bootstrap = r#"
const fs = require("node:fs");
const { pathToFileURL } = require("node:url");
const input = JSON.parse(fs.readFileSync(0, "utf8"));
(async () => {
  const mod = await import(pathToFileURL(input.scriptPath).href);
  const entry = mod.default || mod[input.workflow];
  if (typeof entry === "function") {
    const out = await entry(input.payload);
    process.stdout.write(JSON.stringify({ status: "completed", result: out ?? null }));
  } else if (entry && typeof entry.run === "function") {
    const out = await entry.run(input.payload);
    process.stdout.write(JSON.stringify(out && typeof out === "object" && "status" in out ? out : { status: "completed", result: out ?? null }));
  } else {
    process.stdout.write(JSON.stringify({ status: "completed", result: entry ?? null }));
  }
})().catch((err) => {
  process.stderr.write(String(err && err.stack ? err.stack : err));
  process.exit(1);
});
"#;
    let mut child = Command::new("node")
        .args(["--experimental-strip-types", "-e", bootstrap])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Node.js runtime unavailable to start workflow: {e}"))?;
    let input_json = json!({
        "scriptPath": path_str,
        "workflow": workflow,
        "payload": payload,
    })
    .to_string();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input_json.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed while waiting for workflow runner: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Workflow exited with status {}", output.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<Value>(stdout.trim())
        .map_err(|e| format!("Invalid workflow runner JSON output: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::test_state;

    #[test]
    fn off_refuses_get_and_empty_definitions() {
        let (_home, state) = test_state();
        let err = get(&state, &json!({ "runId": "r1" })).unwrap_err();
        match err {
            RpcError::Fail(v) => {
                assert_eq!(v["_tag"], "WorkflowRequestError");
                assert!(v["message"].as_str().unwrap().contains("Workflows are off"));
            }
            _ => panic!("fail"),
        }
        let defs = get_definition(&state).unwrap();
        assert_eq!(defs["files"], json!([]));
        assert!(defs["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Workflows are off"));
    }

    #[test]
    fn enabled_reads_runs_and_definitions() {
        let (_home, state) = test_state();
        state
            .settings
            .apply_patch(&json!({ "workflowsEnabled": true }));
        save_definition(
            &state,
            &json!({
                "name": "release.ts",
                "source": "export default workflow(\"release\", { version: 2, payload: Schema.Struct({}) }, () => Effect.void)",
            }),
        )
        .unwrap();
        let defs = get_definition(&state).unwrap();
        assert_eq!(defs["files"][0]["name"], "release.ts");
        assert_eq!(defs["files"][0]["workflows"][0], "release@2");
        let now = now_iso();
        state
            .db
            .with_conn(|conn| -> Result<(), String> {
                conn.execute(
                    "INSERT INTO workflow_runs (run_id, workflow, version, engine_tag, idempotency_key, title, status, pauses, started_at, updated_at) VALUES ('run-1', 'release', 2, 'e', 'k', 'Release', 'paused', 1, ?1, ?1)",
                    params![now],
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        let detail = get(&state, &json!({ "runId": "run-1" })).unwrap();
        assert_eq!(detail["run"]["status"], "paused");
        resume(&state, &json!({ "runId": "run-1" })).unwrap();
        let detail = get(&state, &json!({ "runId": "run-1" })).unwrap();
        assert_eq!(detail["run"]["status"], "running");
        cancel(&state, &json!({ "runId": "run-1", "reason": "stop" })).unwrap();
        let detail = get(&state, &json!({ "runId": "run-1" })).unwrap();
        assert_eq!(detail["run"]["status"], "cancelled");
    }

    #[test]
    fn start_run_executes_ts_workflow_via_node() {
        let (_home, state) = test_state();
        state
            .settings
            .apply_patch(&json!({ "workflowsEnabled": true }));
        save_definition(
            &state,
            &json!({
                "name": "greet.ts",
                "source": "export default async function greet(payload: { who?: string }) { return { hello: payload.who ?? 'world' }; }",
            }),
        )
        .unwrap();
        let detail = start_run(
            &state,
            &json!({
                "workflow": "greet",
                "file": "greet.ts",
                "payload": { "who": "rs3code" },
            }),
        )
        .unwrap();
        assert_eq!(detail["run"]["status"], "completed");
        assert_eq!(detail["run"]["result"]["hello"], "rs3code");
    }
}
