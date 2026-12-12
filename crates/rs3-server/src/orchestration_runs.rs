use crate::orchestration::{list, required};
use crate::orchestration_commands::{lookup_receipt, receipt, sequence};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Turns {
    pub(crate) launch: Mutex<()>,
    inner: Mutex<HashMap<String, ActiveTurn>>,
}

struct ActiveTurn {
    run: String,
    stop: Option<oneshot::Sender<()>>,
}

fn error(e: rusqlite::Error) -> String {
    e.to_string()
}

fn active(status: &Value) -> bool {
    matches!(status.as_str(), Some("starting" | "running" | "waiting"))
}

fn run_projection(state: &AppState, id: &str) -> Result<Value, String> {
    state
        .db
        .thread_projection(id)
        .ok_or_else(|| "Thread not found".to_owned())
}

fn active_run(projection: &Value) -> Option<&Value> {
    list(projection, "runs")
        .iter()
        .rev()
        .find(|run| active(&run["status"]))
}

fn queued_runs(projection: &Value) -> Vec<&Value> {
    let mut queued: Vec<_> = list(projection, "runs")
        .iter()
        .filter(|run| run["status"] == "queued")
        .collect();
    queued.sort_by_key(|run| {
        run["queuePosition"]
            .as_u64()
            .or_else(|| run["ordinal"].as_u64())
    });
    queued
}

fn publish(state: &AppState, thread: &str, sequence: i64) {
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
}

fn update_run(conn: &Connection, run: &Value, status: &str, time: &str) -> rusqlite::Result<()> {
    let mut payload = run.clone();
    payload["status"] = json!(status);
    if status != "queued" {
        payload["queuePosition"] = Value::Null;
    }
    match status {
        "running" => payload["startedAt"] = json!(time),
        "interrupted" | "cancelled" | "failed" => payload["completedAt"] = json!(time),
        _ => {}
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_runs SET status = ?2, completed_at = ?3, payload_json = ?4 WHERE run_id = ?1",
        params![run["id"].as_str(), status, payload["completedAt"].as_str(), payload.to_string()],
    )?;
    if matches!(status, "running" | "interrupted" | "cancelled" | "failed") {
        conn.execute(
            "UPDATE orchestration_v2_projection_nodes SET status = ?2, started_at = COALESCE(?3, started_at),
                completed_at = ?4, payload_json = json_set(payload_json,
                '$.status', ?2, '$.startedAt', COALESCE(?3, started_at), '$.completedAt', ?4)
             WHERE node_id = ?1",
            params![run["rootNodeId"].as_str(), status, payload["startedAt"].as_str(), payload["completedAt"].as_str()],
        )?;
    }
    Ok(())
}

fn edit(conn: &Connection, input: &Value, run: &Value, time: &str) -> Result<Value, String> {
    let id = required(run, "userMessageId")?;
    let text = input["text"].as_str().ok_or("text is required")?;
    let model = input.get("modelSelection");
    let raw: String = conn.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1 AND run_id = ?2",
        params![id, run["id"].as_str()], |row| row.get(0),
    ).map_err(error)?;
    let mut message: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    message["text"] = json!(text);
    message["updatedAt"] = json!(time);
    if let Some(attachments) = input.get("attachments") {
        message["attachments"] = attachments.clone();
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET updated_at = ?2, payload_json = ?3 WHERE message_id = ?1",
        params![id, time, message.to_string()],
    ).map_err(error)?;
    conn.execute(
        "UPDATE orchestration_v2_projection_turn_items SET updated_at = ?2, payload_json = json_set(payload_json,
            '$.text', ?3, '$.attachments', json(?4), '$.updatedAt', ?2)
         WHERE run_id = ?1 AND type = 'user_message' AND json_extract(payload_json, '$.messageId') = ?5",
        params![run["id"].as_str(), time, text, message["attachments"].to_string(), id],
    ).map_err(error)?;
    if let Some(model) = model {
        let provider = required(model, "instanceId")?;
        if provider != "codex" {
            return Err("Provider is not available in the Rust server".into());
        }
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET provider_instance_id = ?2, payload_json = json_set(payload_json,
             '$.modelSelection', json(?3), '$.providerInstanceId', ?2) WHERE run_id = ?1",
            params![run["id"].as_str(), provider, model.to_string()],
        ).map_err(error)?;
    }
    Ok(message)
}

fn set_hold(conn: &Connection, thread: &str, hold: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.rs3QueueHeld', json(?2)) WHERE thread_id = ?1",
        params![thread, hold.to_string()],
    )?;
    Ok(())
}

fn queued_command(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let kind = required(cmd, "type")?;
    let command = required(cmd, "commandId")?;
    let mut turns = state.turns.inner.lock().unwrap();
    let projection = run_projection(state, thread)?;
    let mut queued = queued_runs(&projection);
    let time = now();
    let finished = {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(sequence) = lookup_receipt(&tx, command, kind, thread)? {
            return Ok(sequence);
        }
        let mut event = None;
        let mut start = None;
        if kind == "queue.resume" {
            set_hold(&tx, thread, false).map_err(error)?;
            if active_run(&projection).is_none() && !turns.contains_key(thread) {
                start = queued.first().copied();
            }
        } else {
            let run_id = required(cmd, "runId")?;
            let position = queued.iter().position(|run| run["id"] == run_id);
            let run = position.map(|index| queued[index]);
            match kind {
                "prepared-run.release"
                | "prepared-run.progress"
                | "prepared-run.fail"
                | "prepared-run.retry" => {
                    let preparing = list(&projection, "runs")
                        .iter()
                        .find(|run| {
                            run["id"] == run_id
                                && matches!(run["status"].as_str(), Some("preparing" | "failed"))
                        })
                        .ok_or("Run is not being prepared")?;
                    let mut record = preparing.clone();
                    match kind {
                        "prepared-run.release" => {
                            if active_run(&projection).is_some() || turns.contains_key(thread) {
                                update_run(&tx, preparing, "queued", &time).map_err(error)?;
                            } else {
                                start = Some(preparing);
                            }
                        }
                        "prepared-run.progress" => {
                            record["workspacePreparationPhase"] = cmd["phase"].clone();
                            update_run(&tx, &record, "preparing", &time).map_err(error)?;
                        }
                        "prepared-run.fail" => {
                            record["failure"] = cmd["failure"].clone();
                            update_run(&tx, &record, "failed", &time).map_err(error)?;
                        }
                        _ => {
                            if preparing["status"] != "failed" {
                                return Err("Run preparation has not failed".into());
                            }
                            if active_run(&projection).is_some() || turns.contains_key(thread) {
                                return Err("A turn is already running".into());
                            }
                            start = Some(preparing);
                        }
                    }
                    event = Some(("run.updated", record));
                }
                "queued-run.start" => {
                    if active_run(&projection).is_some() || turns.contains_key(thread) {
                        return Err("A turn is already running".into());
                    }
                    start = Some(run.ok_or("Run is not queued")?);
                    set_hold(&tx, thread, false).map_err(error)?;
                }
                "queued-run.edit" => {
                    let message = edit(&tx, cmd, run.ok_or("Run is not queued")?, &time)?;
                    event = Some(("message.updated", message));
                }
                "queued-run.cancel" => {
                    let run = run.ok_or("Run is not queued")?;
                    update_run(&tx, run, "cancelled", &time).map_err(error)?;
                    let mut record = run.clone();
                    record["status"] = json!("cancelled");
                    record["completedAt"] = json!(time);
                    record["queuePosition"] = Value::Null;
                    event = Some(("run.updated", record));
                }
                "queued-run.reorder" => {
                    let run = queued.remove(position.ok_or("Run is not queued")?);
                    let before = cmd["beforeRunId"].as_str();
                    if before != Some(run_id) {
                        let index = match before {
                            Some(before) => queued
                                .iter()
                                .position(|run| run["id"] == before)
                                .ok_or("Destination run is not queued")?,
                            None => queued.len(),
                        };
                        queued.insert(index, run);
                        for (idx, run) in queued.iter().enumerate() {
                            tx.execute(
                                "UPDATE orchestration_v2_projection_runs SET payload_json = json_set(payload_json, '$.queuePosition', ?2) WHERE run_id = ?1",
                                params![run["id"].as_str(), idx + 1],
                            ).map_err(error)?;
                        }
                        let mut record = run.clone();
                        record["queuePosition"] = json!(index + 1);
                        event = Some(("run.updated", record));
                    }
                }
                _ => return Err("Invalid queue command".into()),
            }
        }
        if let Some(run) = start {
            update_run(&tx, run, "running", &time).map_err(error)?;
            let mut record = run.clone();
            record["status"] = json!("running");
            record["startedAt"] = json!(time);
            record["queuePosition"] = Value::Null;
            event = Some(("run.updated", record));
        }
        let seq = if let Some((kind, payload)) = event {
            crate::db::Database::append_thread_event(&tx, thread, kind, command, &time, &payload)
                .map_err(error)?
        } else {
            sequence(&tx).map_err(error)?
        };
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        (seq, start.and_then(|run| run["id"].as_str()))
    };
    if let Some(run) = finished.1 {
        spawn(state, thread, run, &mut turns)?;
    }
    publish(state, thread, finished.0);
    Ok(finished.0)
}

fn answer_request(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let request_id = required(cmd, "requestId")?;
    let command = required(cmd, "commandId")?;
    let kind = required(cmd, "type")?;
    let mut turns = state.turns.inner.lock().unwrap();
    if let Some(seq) = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, thread)? {
        return Ok(seq);
    }
    let projection = run_projection(state, thread)?;
    let request = list(&projection, "runtimeRequests")
        .iter()
        .find(|request| request["id"] == request_id)
        .ok_or("Runtime request was not found")?;
    if request["status"] != "pending" {
        return Err("The runtime request has already been resolved".into());
    }
    if request["responseCapability"]["type"] == "not_resumable" {
        return Err(request["responseCapability"]["reason"]
            .as_str()
            .unwrap_or("Runtime request is not resumable")
            .into());
    }
    if request["kind"] != "user_input" || request["responseCapability"]["type"] != "message" {
        return Err("The live provider session for this request is unavailable".into());
    }
    if cmd.get("feedback").is_some() {
        return Err("Feedback requires a live approval".into());
    }
    let cancelled = kind == "thread.user-input.dismiss"
        || matches!(cmd["decision"].as_str(), Some("cancel" | "decline"));
    let item = list(&projection, "turnItems")
        .iter()
        .find(|item| item["type"] == "user_input_request" && item["nodeId"] == request["nodeId"]);
    let mut attachments = Vec::new();
    let mut replies = Vec::new();
    if !cancelled {
        let item = item.ok_or("The question for this request was not found")?;
        for question in list(item, "questions") {
            let id = required(question, "id")?;
            let label = required(question, "question")?;
            let answer = &cmd["answers"][id];
            let files = cmd["attachmentsByQuestionId"][id]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let text = match answer {
                Value::String(text) => text.trim().to_owned(),
                Value::Array(values)
                    if values.is_empty()
                        && question["multiSelect"] == true
                        && question["required"] != true =>
                {
                    "None selected".into()
                }
                Value::Array(values) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => String::new(),
            };
            if text.is_empty() && files.is_empty() {
                if question["required"] == false {
                    continue;
                }
                return Err("Answer each question before sending".into());
            }
            replies.push(if text.is_empty() {
                label.to_owned()
            } else {
                format!("{label}\n{text}")
            });
            attachments.extend(files);
        }
        if replies.is_empty() {
            return Err("Enter an answer before sending".into());
        }
        if projection["thread"]["providerInstanceId"] != "codex"
            || !projection["thread"]["archivedAt"].is_null()
        {
            return Err("The provider is unavailable for this thread".into());
        }
    }
    let time = now();
    let (seq, target) = {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(seq) = lookup_receipt(&tx, command, kind, thread)? {
            return Ok(seq);
        }
        let mut resolved = request.clone();
        resolved["status"] = json!("resolved");
        resolved["resolvedAt"] = json!(time);
        if cancelled {
            resolved["decision"] = json!("cancel");
        }
        if let Some(decision) = cmd.get("decision") {
            resolved["decision"] = decision.clone();
        }
        if let Some(answers) = cmd.get("answers") {
            resolved["answers"] = answers.clone();
        }
        let changed = tx.execute(
            "UPDATE orchestration_v2_projection_runtime_requests SET status='resolved',resolved_at=?3,payload_json=?4
             WHERE runtime_request_id=?1 AND thread_id=?2 AND status='pending'",
            params![request_id,thread,time,resolved.to_string()],
        ).map_err(error)?;
        if changed != 1 {
            return Err("Runtime request changed before it could be answered".into());
        }
        let status = if cancelled { "cancelled" } else { "completed" };
        tx.execute(
            "UPDATE orchestration_v2_projection_nodes SET status=?2,completed_at=?3,
               payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3)
             WHERE node_id=?1",
            params![request["nodeId"].as_str(), status, time],
        )
        .map_err(error)?;
        if let Some(item) = item {
            let mut item = item.clone();
            item["status"] = json!(status);
            item["completedAt"] = json!(time);
            item["updatedAt"] = json!(time);
            if let Some(answers) = cmd.get("answers") {
                item["answers"] = answers.clone();
            }
            tx.execute(
                "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE turn_item_id=?1",
                params![item["id"].as_str(),status,time,item.to_string()],
            ).map_err(error)?;
            crate::db::Database::append_thread_event(
                &tx,
                thread,
                "turn-item.updated",
                command,
                &time,
                &item,
            )
            .map_err(error)?;
        }
        let request_seq = crate::db::Database::append_thread_event(
            &tx,
            thread,
            "runtime-request.updated",
            command,
            &time,
            &resolved,
        )
        .map_err(error)?;
        let mut target = None;
        let seq = if cancelled {
            request_seq
        } else {
            let queued = turns.contains_key(thread)
                || active_run(&projection).is_some()
                || projection["thread"]["rs3QueueHeld"] == true;
            let response = json!({"text":replies.join("\n\n"),"attachments":attachments,"creationSource":"server"});
            let (seq, run) = crate::db::Database::insert_user_turn(
                &tx,
                &projection["thread"],
                thread,
                &format!("async-answer:{request_id}"),
                &response,
                command,
                if queued { "queued" } else { "running" },
                &time,
            )?;
            if !queued {
                target = Some(run);
            }
            seq
        };
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        (seq, target)
    };
    if let Some(run) = target {
        spawn(state, thread, &run, &mut turns)?;
    }
    publish(state, thread, seq);
    Ok(seq)
}

fn detach(state: &AppState, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let command = required(cmd, "commandId")?;
    let session = required(cmd, "providerSessionId")?;
    let kind = "provider-session.detach";
    let time = now();
    let seq = {
        let mut connection = state.db.conn.lock().unwrap();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(seq) = lookup_receipt(&tx, command, kind, thread)? {
            return Ok(seq);
        }
        let count = tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id=?1 AND thread_id=?2",
            params![session,thread],
        ).map_err(error)?;
        if count == 0 {
            return Err("Provider session does not belong to this thread".into());
        }
        let mut event = json!({"providerSessionId":session,"detachedAt":time});
        if let Some(reason) = cmd.get("reason") {
            event["reason"] = reason.clone();
        }
        let seq = crate::db::Database::append_thread_event(
            &tx,
            thread,
            "provider-session.detached",
            command,
            &time,
            &event,
        )
        .map_err(error)?;
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        seq
    };
    publish(state, thread, seq);
    Ok(seq)
}

fn promote(state: &AppState, cmd: &Value) -> Result<i64, String> {
    let projection = run_projection(state, required(cmd, "threadId")?)?;
    if !queued_runs(&projection)
        .iter()
        .any(|run| run["id"] == cmd["queuedRunId"])
    {
        return Err("The selected run is no longer queued".into());
    }
    if !active_run(&projection).is_some_and(|run| run["id"] == cmd["targetRunId"]) {
        return Err("The target run is no longer active".into());
    }
    Err("The Codex exec transport does not support live steering".into())
}

pub(crate) fn command(state: &Arc<AppState>, cmd: &Value) -> Result<Option<i64>, String> {
    let kind = required(cmd, "type")?;
    let sequence = match kind {
        "message.dispatch" => dispatch_message(state, cmd)?,
        "queued-message.promote-to-steer" => promote(state, cmd)?,
        "provider-session.detach" => detach(state, cmd)?,
        "runtime-request.respond" | "thread.user-input.dismiss" => answer_request(state, cmd)?,
        "queue.resume"
        | "queued-run.start"
        | "queued-run.edit"
        | "queued-run.reorder"
        | "queued-run.cancel"
        | "prepared-run.release"
        | "prepared-run.progress"
        | "prepared-run.fail"
        | "prepared-run.retry" => queued_command(state, cmd)?,
        "thread.stop" | "run.interrupt" => stop(state, cmd, false)?.0,
        "checkpoint.rollback" => {
            let turns = state.turns.inner.lock().unwrap();
            if turns.contains_key(required(cmd, "threadId")?) {
                return Err("The provider process is still stopping".into());
            }
            let sequence = crate::orchestration_checkpoints::rollback(state, cmd)?;
            publish(state, required(cmd, "threadId")?, sequence);
            sequence
        }
        _ => return Ok(None),
    };
    Ok(Some(sequence))
}

pub(crate) fn dispatch_message(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let message = required(cmd, "messageId")?;
    let command = required(cmd, "commandId")?;
    let mut turns = state.turns.inner.lock().unwrap();
    if let Some(sequence) = lookup_receipt(
        &state.db.conn.lock().unwrap(),
        command,
        "message.dispatch",
        thread,
    )? {
        return Ok(sequence);
    }
    let projection = run_projection(state, thread)?;
    if !projection["thread"]["archivedAt"].is_null() {
        return Err("Thread is archived".into());
    }
    let selection = cmd
        .get("modelSelection")
        .unwrap_or(&projection["thread"]["modelSelection"]);
    crate::orchestration::assert_codex_enabled(
        state,
        required(&projection["thread"], "projectId")?,
        required(selection, "instanceId")?,
    )?;
    let mode = cmd["dispatchMode"]["type"]
        .as_str()
        .unwrap_or("start_immediately");
    let running = active_run(&projection);
    let busy = running.is_some() || turns.contains_key(thread);
    let status = match mode {
        "defer_start" => "preparing",
        "queue_after_active" if busy || projection["thread"]["rs3QueueHeld"] == true => "queued",
        "start_immediately" if busy => return Err("A turn is already running".into()),
        "queue_after_active" | "start_immediately" => "running",
        "restart_active" => {
            let run = running
                .filter(|run| run["id"] == cmd["dispatchMode"]["targetRunId"])
                .ok_or("The target run is no longer active")?;
            if !turns.get(thread).is_some_and(|turn| run["id"] == turn.run) {
                return Err("The provider turn is unavailable".into());
            }
            "queued"
        }
        "steer_active" => {
            return Err("The Codex exec transport does not support live steering".into())
        }
        _ => return Err("Invalid dispatch mode".into()),
    };
    let (seq, run) = state
        .db
        .add_user_message(thread, message, cmd, command, status, &now())?;
    if status == "running" {
        spawn(state, thread, &run, &mut turns)?;
    }
    if mode == "restart_active" {
        if let Some(stop) = turns.get_mut(thread).and_then(|turn| turn.stop.take()) {
            let _ = stop.send(());
        }
    }
    publish(state, thread, seq);
    Ok(seq)
}

fn spawn(
    state: &Arc<AppState>,
    thread: &str,
    run: &str,
    turns: &mut HashMap<String, ActiveTurn>,
) -> Result<(), String> {
    let projection = run_projection(state, thread)?;
    let record = list(&projection, "runs")
        .iter()
        .find(|record| record["id"] == run)
        .ok_or("Run not found")?;
    let message = list(&projection, "messages")
        .iter()
        .find(|message| message["id"] == record["userMessageId"])
        .ok_or("User message not found")?;
    let (stop, cancel) = oneshot::channel();
    turns.insert(
        thread.to_owned(),
        ActiveTurn {
            run: run.to_owned(),
            stop: Some(stop),
        },
    );
    let (context, transfers) = if record["freshContext"] == true {
        (String::new(), Vec::new())
    } else {
        crate::orchestration_lineage::pending_context(state, thread)
    };
    let args =
        crate::threads::CodexTurn::new(state, &projection["thread"], record, message, &context);
    let state = Arc::clone(state);
    let thread = thread.to_owned();
    let run = run.to_owned();
    tokio::spawn(async move {
        let checkpoint = |before| {
            let state = Arc::clone(&state);
            let thread = thread.clone();
            let run = run.clone();
            tokio::task::spawn_blocking(move || {
                crate::orchestration_checkpoints::capture(&state, &thread, &run, before)
            })
        };
        let _ = checkpoint(true).await;
        let outcome = crate::threads::run_codex(&state, &thread, args, cancel).await;
        let _ = checkpoint(false).await;
        let mut turns = state.turns.inner.lock().unwrap();
        if turns.get(&thread).is_some_and(|turn| turn.run == run) {
            turns.remove(&thread);
        }
        let time = now();
        let (seq, status, result) = match outcome {
            Some(Ok(reply)) => (
                state
                    .db
                    .add_assistant_message(&thread, &run, &reply, "completed", &time),
                "completed",
                Some(reply),
            ),
            Some(Err(message)) => (
                state
                    .db
                    .add_assistant_message(&thread, &run, &message, "failed", &time),
                "failed",
                Some(message),
            ),
            None => (
                finish_cancelled(&state, &thread, &run, &time),
                "interrupted",
                None,
            ),
        };
        if seq.is_ok() && status == "completed" && !transfers.is_empty() {
            let _ = crate::orchestration_lineage::consume_context(
                &state, &thread, &run, &transfers, &time,
            );
        }
        publish(
            &state,
            &thread,
            seq.unwrap_or_else(|_| state.db.max_sequence()),
        );
        if !turns.contains_key(&thread) {
            let _ = resume_next(&state, &thread, &mut turns, &time);
        }
        drop(turns);
        crate::orchestration_delegation::finished(
            &state,
            &thread,
            status,
            result.as_deref(),
            &time,
        );
    });
    Ok(())
}

fn finish_cancelled(state: &AppState, thread: &str, run: &str, time: &str) -> Result<i64, String> {
    let projection = run_projection(state, thread)?;
    let conn = state.db.conn.lock().unwrap();
    if let Some(run) = active_run(&projection).filter(|record| record["id"] == run) {
        update_run(&conn, run, "interrupted", time).map_err(error)?;
    }
    sequence(&conn).map_err(error)
}

fn resume_next(
    state: &Arc<AppState>,
    thread: &str,
    turns: &mut HashMap<String, ActiveTurn>,
    time: &str,
) -> Result<(), String> {
    let projection = run_projection(state, thread)?;
    if active_run(&projection).is_some()
        || projection["thread"]["rs3QueueHeld"] == true
        || !projection["thread"]["archivedAt"].is_null()
    {
        return Ok(());
    }
    if let Some(run) = queued_runs(&projection).first() {
        let seq = {
            let mut conn = state.db.conn.lock().unwrap();
            let tx = conn.transaction().map_err(error)?;
            update_run(&tx, run, "running", time).map_err(error)?;
            let mut record = (*run).clone();
            record["status"] = json!("running");
            record["startedAt"] = json!(time);
            record["queuePosition"] = Value::Null;
            let seq = crate::db::Database::append_thread_event(
                &tx,
                thread,
                "run.updated",
                "",
                time,
                &record,
            )
            .map_err(error)?;
            tx.commit().map_err(error)?;
            seq
        };
        spawn(state, thread, required(run, "id")?, turns)?;
        publish(state, thread, seq);
    }
    Ok(())
}

fn stop(state: &Arc<AppState>, cmd: &Value, force: bool) -> Result<(i64, bool), String> {
    let thread = required(cmd, "threadId")?;
    let kind = required(cmd, "type")?;
    let command = required(cmd, "commandId")?;
    let mut turns = state.turns.inner.lock().unwrap();
    if let Some(sequence) = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, thread)? {
        return Ok((sequence, false));
    }
    let projection = run_projection(state, thread)?;
    let requested = cmd["runId"].as_str();
    if force
        && requested.is_some()
        && list(&projection, "runs")
            .iter()
            .last()
            .and_then(|run| run["id"].as_str())
            != requested
    {
        return Err("A new turn started, so nothing was force stopped.".into());
    }
    let run = active_run(&projection)
        .filter(|run| requested.is_none() || run["id"].as_str() == requested);
    let hold = kind == "thread.stop" || cmd["holdQueue"] == true || force;
    let time = now();
    let seq = {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn.transaction().map_err(error)?;
        if hold {
            set_hold(&tx, thread, true).map_err(error)?;
        }
        let seq = if let Some(run) = run {
            update_run(&tx, run, "interrupted", &time).map_err(error)?;
            tx.execute(
                "UPDATE orchestration_v2_projection_turn_items SET status='interrupted',updated_at=?2,
                   payload_json=json_set(payload_json,'$.status','interrupted','$.completedAt',?2,'$.updatedAt',?2)
                 WHERE run_id=?1 AND status IN ('pending','running','waiting')",
                params![run["id"].as_str(),time],
            ).map_err(error)?;
            let mut record = run.clone();
            record["status"] = json!("interrupted");
            record["completedAt"] = json!(time);
            crate::db::Database::append_thread_event(
                &tx,
                thread,
                "run.updated",
                command,
                &time,
                &record,
            )
            .map_err(error)?
        } else {
            sequence(&tx).map_err(error)?
        };
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        seq
    };
    let signalled = if let Some(run) = run {
        if turns.get(thread).is_some_and(|turn| run["id"] == turn.run) {
            turns
                .get_mut(thread)
                .and_then(|turn| turn.stop.take())
                .is_some_and(|stop| stop.send(()).is_ok())
        } else {
            false
        }
    } else {
        false
    };
    publish(state, thread, seq);
    if !hold && !signalled && !turns.contains_key(thread) {
        resume_next(state, thread, &mut turns, &time)?;
    }
    Ok((seq, signalled))
}

pub(crate) fn force_stop(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    let mut cmd = input.clone();
    cmd["type"] = json!("thread.stop");
    cmd["commandId"] = json!(uuid::Uuid::new_v4().to_string());
    let (_, signalled) = stop(state, &cmd, true)?;
    Ok(
        json!({"outcome":if signalled { "releasing" } else { "released" }, "sharedWithThreadIds":[]}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn queued_edits_and_stop_keep_run_and_message_records_consistent() {
        let db = Database::open_in_memory();
        let time = "2026-01-01T00:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t","projectId":"p","title":"Test","providerInstanceId":"codex",
                "modelSelection":{"instanceId":"codex","model":"test"},
                "runtimeMode":"full-access","interactionMode":"default","updatedAt":time,
            }),
            "create",
            time,
        )
        .unwrap();
        let (_, run) = db
            .add_user_message(
                "t",
                "m",
                &json!({"text":"first"}),
                "dispatch",
                "queued",
                time,
            )
            .unwrap();
        assert!(db
            .add_user_message(
                "t",
                "m",
                &json!({"text":"duplicate"}),
                "duplicate",
                "queued",
                time
            )
            .is_err());
        let projection = db.thread_projection("t").unwrap();
        let queue = queued_runs(&projection);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0]["id"], run);
        let receipt_seq = lookup_receipt(
            &db.conn.lock().unwrap(),
            "dispatch",
            "message.dispatch",
            "t",
        )
        .unwrap();
        assert!(receipt_seq.is_some());

        {
            let conn = db.conn.lock().unwrap();
            edit(
                &conn,
                &json!({"text":"edited","attachments":[]}),
                queue[0],
                time,
            )
            .unwrap();
            update_run(&conn, queue[0], "running", time).unwrap();
        }
        let projection = db.thread_projection("t").unwrap();
        assert_eq!(list(&projection, "messages")[0]["text"], "edited");
        assert_eq!(list(&projection, "turnItems")[0]["text"], "edited");
        let active = active_run(&projection).unwrap();
        update_run(&db.conn.lock().unwrap(), active, "interrupted", time).unwrap();
        db.add_assistant_message("t", &run, "late provider output", "completed", time)
            .unwrap();
        let projection = db.thread_projection("t").unwrap();
        assert_eq!(list(&projection, "runs")[0]["status"], "interrupted");
        assert_eq!(list(&projection, "messages").len(), 1);
    }
}
