use crate::orchestration::{list, required};
use crate::orchestration_commands::{lookup_receipt, receipt, sequence};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub(crate) struct Turns {
    pub(crate) launch: Mutex<()>,
    pub(crate) checkpoints: Mutex<()>,
    pub(crate) preparations: Mutex<HashMap<String, (String, oneshot::Sender<()>)>>,
    pub(crate) workspace_holds: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    pub(crate) workspace_failures: Mutex<HashMap<String, String>>,
    inner: Mutex<HashMap<String, ActiveTurn>>,
}

impl Turns {
    pub(crate) fn hold_workspace(&self, thread: &str) {
        self.workspace_failures.lock().unwrap().remove(thread);
        self.workspace_holds
            .lock()
            .unwrap()
            .entry(thread.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()));
    }

    pub(crate) fn release_workspace(&self, thread: &str, failure: Option<String>) {
        if let Some(failure) = failure {
            self.workspace_failures
                .lock()
                .unwrap()
                .insert(thread.to_owned(), failure);
        }
        if let Some(notify) = self.workspace_holds.lock().unwrap().remove(thread) {
            notify.notify_waiters();
        }
    }
}

struct ActiveTurn {
    run: String,
    driver: &'static str,
    stop: Option<oneshot::Sender<()>>,
    controls: mpsc::Sender<crate::codex_session::Control>,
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

fn force_stop_target(projection: &Value) -> Option<&Value> {
    active_run(projection).or_else(|| {
        list(projection, "runs")
            .iter()
            .rev()
            .find(|run| run["status"] != "queued")
    })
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

pub(crate) fn update_run(
    conn: &Connection,
    run: &Value,
    status: &str,
    time: &str,
) -> rusqlite::Result<()> {
    let mut payload = run.clone();
    payload["status"] = json!(status);
    if status != "queued" {
        payload["queuePosition"] = Value::Null;
    }
    match status {
        "running" => {
            payload["startedAt"] = json!(time);
            payload["completedAt"] = Value::Null;
            if let Some(record) = payload.as_object_mut() {
                record.remove("failure");
            }
        }
        "interrupted" | "cancelled" | "failed" => payload["completedAt"] = json!(time),
        _ => {}
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_runs SET status = ?2, completed_at = ?3, payload_json = ?4 WHERE run_id = ?1",
        params![run["id"].as_str(), status, payload["completedAt"].as_str(), payload.to_string()],
    )?;
    if matches!(
        status,
        "preparing" | "running" | "interrupted" | "cancelled" | "failed"
    ) {
        let node_status = if status == "preparing" {
            "pending"
        } else {
            status
        };
        conn.execute(
            "UPDATE orchestration_v2_projection_nodes SET status = ?2, started_at = COALESCE(?3, started_at),
                completed_at = ?4, payload_json = json_set(payload_json,
                '$.status', ?2, '$.startedAt', COALESCE(?3, started_at), '$.completedAt', ?4)
             WHERE node_id = ?1",
            params![run["rootNodeId"].as_str(), node_status, payload["startedAt"].as_str(), payload["completedAt"].as_str()],
        )?;
    }
    Ok(())
}

pub(crate) fn cancel_queued(
    conn: &Connection,
    run: &Value,
    time: &str,
    command: &str,
) -> Result<Value, String> {
    use rusqlite::OptionalExtension;
    let thread = required(run, "threadId")?;
    let run_id = required(run, "id")?;
    update_run(conn, run, "cancelled", time).map_err(error)?;
    if let Some(message) = run["userMessageId"].as_str() {
        crate::orchestration_delivery::finish_card(
            conn,
            thread,
            message,
            "cancelled",
            time,
            command,
        )?;
    }
    if let Some(id) = run["rootNodeId"].as_str() {
        let payload:Option<String>=conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1 AND thread_id=?2 AND run_id=?3",
            params![id,thread,run_id],|row|row.get(0),
        ).optional().map_err(error)?;
        if let Some(payload) = payload {
            let node = serde_json::from_str(&payload).map_err(|error| error.to_string())?;
            crate::db::Database::append_thread_event(
                conn,
                thread,
                "node.updated",
                command,
                time,
                &node,
            )
            .map_err(error)?;
        }
    }
    if let Some(id) = run["activeAttemptId"].as_str() {
        let payload: Option<String> = conn
            .query_row(
                "UPDATE orchestration_v2_projection_run_attempts SET status='cancelled',
                 payload_json=json_set(payload_json,'$.status','cancelled','$.completedAt',?4)
              WHERE attempt_id=?1 AND thread_id=?2 AND run_id=?3 RETURNING payload_json",
                params![id, thread, run_id, time],
                |row| row.get(0),
            )
            .optional()
            .map_err(error)?;
        if let Some(payload) = payload {
            let attempt = serde_json::from_str(&payload).map_err(|error| error.to_string())?;
            crate::db::Database::append_thread_event(
                conn,
                thread,
                "run-attempt.updated",
                command,
                time,
                &attempt,
            )
            .map_err(error)?;
        }
    }
    let mut record = run.clone();
    record["status"] = json!("cancelled");
    record["completedAt"] = json!(time);
    record["queuePosition"] = Value::Null;
    Ok(record)
}

fn validate_message_input(text: &str, attachments: &Value) -> Result<(), String> {
    if text.encode_utf16().count() > 120_000 {
        return Err("The message exceeds the provider input limit".into());
    }
    if text.trim().is_empty() && attachments.as_array().is_none_or(Vec::is_empty) {
        return Err("A message needs text or an attachment".into());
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
    if !message["notification"].is_null() || !message["delegatedCompletion"].is_null() {
        return Err("Automatic completion deliveries cannot be edited".into());
    }
    if !message["context"]["guest"].is_null() {
        return Err("A guest's message cannot be edited. Cancel it instead.".into());
    }
    let attachments = input.get("attachments").unwrap_or(&message["attachments"]);
    validate_message_input(text, attachments)?;
    message["text"] = json!(text);
    message["updatedAt"] = json!(time);
    if let Some(attachments) = input.get("attachments") {
        crate::orchestration_attachments::cleanup(
            conn,
            required(run, "threadId")?,
            list(&message, "attachments"),
            attachments.as_array().ok_or("Invalid attachments")?,
        )?;
        message["attachments"] = attachments.clone();
    }
    if let Some(context) = input.get("context") {
        message["context"] = context.clone();
    }
    if let Some(context) = message["context"].as_object_mut() {
        context.remove("guest");
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET updated_at = ?2, payload_json = ?3 WHERE message_id = ?1",
        params![id, time, message.to_string()],
    ).map_err(error)?;
    conn.execute(
        "UPDATE orchestration_v2_projection_turn_items SET updated_at = ?2, payload_json = json_set(payload_json,
            '$.text', ?3, '$.attachments', json(?4), '$.updatedAt', ?2, '$.context',json(?6))
         WHERE run_id = ?1 AND type = 'user_message' AND json_extract(payload_json, '$.messageId') = ?5",
        params![run["id"].as_str(), time, text, message["attachments"].to_string(), id,message["context"].to_string()],
    ).map_err(error)?;
    if let Some(model) = model {
        let provider = required(model, "instanceId")?;
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET provider_instance_id = ?2, payload_json = json_set(payload_json,
             '$.modelSelection', json(?3), '$.providerInstanceId', ?2, '$.rs3FollowsThreadSelection',json('false')) WHERE run_id = ?1",
            params![run["id"].as_str(), provider, model.to_string()],
        ).map_err(error)?;
    }
    Ok(message)
}

pub(crate) fn set_hold(conn: &Connection, thread: &str, hold: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.rs3QueueHeld', json(?2)) WHERE thread_id = ?1",
        params![thread, hold.to_string()],
    )?;
    Ok(())
}

fn limit_holds_queue(projection: &Value, provider: &str, now: i64) -> bool {
    let recovery = &projection["thread"]["limitRecovery"];
    crate::orchestration_commands::epoch(&recovery["resetAt"]).is_some_and(|reset| reset > now)
        && list(projection, "runs")
            .iter()
            .rev()
            .find(|run| !run["startedAt"].is_null())
            .is_some_and(|run| {
                run["id"] == recovery["runId"]
                    && run["status"] == "failed"
                    && run["providerInstanceId"] == provider
            })
}

fn queued_command(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let kind = required(cmd, "type")?;
    let command = required(cmd, "commandId")?;
    let mut turns = state.turns.inner.lock().unwrap();
    let projection = run_projection(state, thread)?;

    if let Some(seq) = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, thread)? {
        return Ok(seq);
    }
    if !projection["thread"]["archivedAt"].is_null() {
        return Err("Thread is archived".into());
    }
    let project = required(&projection["thread"], "projectId")?;
    if let Some(provider) = cmd["modelSelection"]["instanceId"].as_str() {
        crate::orchestration::assert_provider_enabled(state, project, provider)?;
    }
    if matches!(kind, "queue.resume" | "queued-run.start") {
        let queued = queued_runs(&projection);
        let next = if kind == "queued-run.start" {
            let next = queued
                .iter()
                .find(|run| run["id"] == cmd["runId"])
                .ok_or("Run is not queued")?;
            let manual = list(&projection, "messages").iter().any(|message| {
                message["id"] == next["userMessageId"]
                    && message["role"] == "user"
                    && message["notification"].is_null()
                    && message["delegatedCompletion"].is_null()
            });
            if !manual {
                return Err("Only a queued user message can be sent now".into());
            }
            Some(*next)
        } else {
            queued.first().copied()
        };
        if let Some(provider) = next.and_then(|run| run["providerInstanceId"].as_str()) {
            crate::orchestration::assert_provider_enabled(state, project, provider)?;
            if limit_holds_queue(&projection, provider, crate::auth::now_ms()) {
                return Err("Continue the limited thread before resuming its queue".into());
            }
        }
    }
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
        let mut preparation = None;
        let mut start = None;
        let mut retry = None;
        if kind == "queue.resume" {
            set_hold(&tx, thread, false).map_err(error)?;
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
                                && matches!(
                                    run["status"].as_str(),
                                    Some("preparing" | "failed" | "interrupted")
                                )
                        })
                        .ok_or("Run is not being prepared")?;
                    if kind != "prepared-run.retry" && preparing["status"] != "preparing" {
                        return Err("The run is no longer preparing".into());
                    }
                    let strategy = preparing
                        .get("workspacePreparation")
                        .unwrap_or(&preparing["rs3WorkspaceStrategy"]);
                    let ticket = preparing["rs3PreparationAttempt"]
                        .as_str()
                        .unwrap_or(run_id);
                    if cmd["rs3PreparationAttempt"]
                        .as_str()
                        .is_some_and(|expected| expected != ticket)
                    {
                        return Err("Workspace preparation changed".into());
                    }
                    let mut record = preparing.clone();
                    match kind {
                        "prepared-run.release" => {
                            if strategy.is_object() && preparing["rs3PreparationStage"] != "ready" {
                                return Err("Workspace preparation has not finished".into());
                            }
                            preparation = Some(crate::orchestration_prepare::item(
                                &tx,
                                &record,
                                "completed",
                                None,
                                &time,
                                command,
                            )?);
                            if active_run(&projection).is_some()
                                || turns.contains_key(thread)
                                || projection["thread"]["rs3QueueHeld"] == true
                            {
                                record["status"] = json!("queued");
                                record["queuePosition"] = preparing["ordinal"].clone();
                                update_run(&tx, &record, "queued", &time).map_err(error)?;
                            } else {
                                start = Some(preparing);
                            }
                        }
                        "prepared-run.progress" => {
                            let phase = required(cmd, "phase")?;
                            if !matches!(phase, "worktree" | "setup") {
                                return Err("Invalid preparation phase".into());
                            }
                            record["workspacePreparationPhase"] = json!(phase);
                            update_run(&tx, &record, "preparing", &time).map_err(error)?;
                            preparation = Some(crate::orchestration_prepare::item(
                                &tx,
                                &record,
                                "running",
                                Some(phase),
                                &time,
                                command,
                            )?);
                        }
                        "prepared-run.fail" => {
                            let failure = &cmd["failure"];
                            required(failure, "message")?;
                            required(failure, "class")?;
                            crate::orchestration_prepare::failure_item(
                                &tx,
                                &record,
                                Some(failure),
                                &time,
                                command,
                            )?;
                            record["failure"] = failure.clone();
                            record["status"] = json!("failed");
                            record["completedAt"] = json!(time);
                            update_run(&tx, &record, "failed", &time).map_err(error)?;
                            preparation = Some(crate::orchestration_prepare::item(
                                &tx, &record, "failed", None, &time, command,
                            )?);
                        }
                        _ => {
                            if !strategy.is_object()
                                || !preparing["startedAt"].is_null()
                                || !(preparing["status"] == "interrupted"
                                    || (preparing["status"] == "failed"
                                        && preparing["failure"]["code"]
                                            == "workspace_preparation_failed"))
                            {
                                return Err("Run has no workspace preparation to retry".into());
                            }
                            if active_run(&projection).is_some()
                                || turns.contains_key(thread)
                                || list(&projection, "runs")
                                    .iter()
                                    .any(|run| run["id"] != run_id && run["status"] == "preparing")
                            {
                                return Err("Another turn is active".into());
                            }
                            record["status"] = json!("preparing");
                            record["completedAt"] = Value::Null;
                            record["rs3PreparationStage"] = Value::Null;
                            record["rs3PreparationAttempt"] = json!(command);
                            crate::orchestration_prepare::failure_item(
                                &tx, &record, None, &time, command,
                            )?;
                            record.as_object_mut().unwrap().remove("failure");
                            set_hold(&tx, thread, false).map_err(error)?;
                            update_run(&tx, &record, "preparing", &time).map_err(error)?;
                            preparation = Some(crate::orchestration_prepare::item(
                                &tx, &record, "running", None, &time, command,
                            )?);
                            retry = Some(run_id);
                        }
                    }
                    if kind != "prepared-run.progress" {
                        event = Some(("run.updated", record));
                    }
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
                    if let Some(message) = run["userMessageId"].as_str() {
                        if let Some(message) = list(&projection, "messages")
                            .iter()
                            .find(|row| row["id"] == message)
                        {
                            crate::orchestration_guest::transition(
                                &tx,
                                thread,
                                &message["context"]["guest"],
                                false,
                                &time,
                                command,
                            )?;
                        }
                        crate::orchestration_delivery::end_delivery(
                            &tx, thread, message, "disposed", &time, command,
                        )?;
                    }
                    let record = cancel_queued(&tx, run, &time, command)?;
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
        } else if let Some(sequence) = preparation {
            sequence
        } else {
            sequence(&tx).map_err(error)?
        };
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        (seq, start.and_then(|run| run["id"].as_str()), retry)
    };
    if let Some(run) = finished.1 {
        spawn(state, thread, run, &mut turns)?;
    }
    if let Some(run) = finished.2 {
        crate::orchestration_prepare::start(state, thread, run, command);
    }
    publish(state, thread, finished.0);
    if kind == "queue.resume" && !turns.contains_key(thread) {
        let _ = resume_next(state, thread, &mut turns, &time);
    }
    drop(turns);
    if matches!(kind, "queue.resume" | "queued-run.cancel") {
        crate::orchestration_delegation::reconcile_pending(state, Some(thread));
    }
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
    if request["responseCapability"]["type"] == "live" {
        let active = turns
            .get(thread)
            .filter(|turn| turn.stop.is_some())
            .ok_or("The live provider session for this request is unavailable")?;
        return crate::orchestration_runtime::respond(
            state,
            thread,
            cmd,
            request,
            &projection,
            &active.controls,
        );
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
        if crate::orchestration::provider_driver(
            state,
            projection["thread"]["providerInstanceId"]
                .as_str()
                .unwrap_or_default(),
        )
        .is_none()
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

fn detach(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let command = required(cmd, "commandId")?;
    let session = required(cmd, "providerSessionId")?;
    let kind = "provider-session.detach";
    let time = now();
    let (seq, last_binding) = {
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
        if let Some(run) = session.strip_prefix("session:rs3:") {
            tx.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.rs3NativeRetired',json('true'))
                  WHERE thread_id=?1 AND json_extract(payload_json,'$.rs3NativeThreadId')=(
                    SELECT json_extract(payload_json,'$.rs3NativeThreadId') FROM orchestration_v2_projection_runs WHERE run_id=?2 AND thread_id=?1)",
                params![thread,run],
            ).map_err(error)?;
            tx.execute(
                "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=NULL
                 WHERE thread_id=?1 AND active_provider_thread_id=(
                    SELECT 'rs3-native:'||json_extract(payload_json,'$.rs3NativeThreadId')
                    FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2)",
                params![thread, run],
            )
            .map_err(error)?;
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
        let (last_binding, retired_seq) =
            crate::orchestration_runtime::retire_session_if_unreferenced(
                &tx, thread, session, command, &time,
            )?;
        let seq = retired_seq.unwrap_or(seq);
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        (seq, last_binding)
    };
    if last_binding {
        if let Some(run) = session.strip_prefix("session:rs3:") {
            let local = state
                .turns
                .inner
                .lock()
                .unwrap()
                .get(thread)
                .is_some_and(|active| active.run == run);
            if local {
                let stop_command = json!({"type":"run.interrupt","runId":run,"threadId":thread,
                    "commandId":format!("{command}:detach-stop")});
                stop(state, &stop_command, false)?;
            }
        }
    }
    publish(state, thread, seq);
    Ok(seq)
}

fn send_steer(
    state: &AppState,
    turns: &HashMap<String, ActiveTurn>,
    thread: &str,
    target: &str,
    cmd: &Value,
    queued: Option<&Value>,
) -> Result<i64, String> {
    let name = required(cmd, "type")?;
    let command = required(cmd, "commandId")?;
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(error)?;
    if let Some(seq) = lookup_receipt(&tx, command, name, thread)? {
        return Ok(seq);
    }
    let turn = turns
        .get(thread)
        .filter(|turn| turn.run == target && turn.stop.is_some())
        .ok_or("The target provider turn is no longer active")?;
    let permit = turn.controls.try_reserve().map_err(|_| {
        let fallback = crate::orchestration_runtime::plan_steer_fallback(false, true);
        format!("The provider cannot receive another steer now (fallback: {fallback})")
    })?;
    let (seq, message, item_id) =
        crate::orchestration_runtime::record_steer(&tx, thread, target, cmd, queued, &time)?;
    receipt(&tx, command, name, thread, &time, seq)?;
    tx.commit().map_err(error)?;
    drop(connection);
    permit.send(crate::codex_session::Control::Steer {
        message: crate::orchestration_attachments::resolve(state, thread, &message),
        item_id,
    });
    publish(state, thread, seq);
    Ok(seq)
}

fn promote(state: &AppState, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let target = required(cmd, "targetRunId")?;
    let command = required(cmd, "commandId")?;
    let turns = state.turns.inner.lock().unwrap();
    if let Some(sequence) = lookup_receipt(
        &state.db.conn.lock().unwrap(),
        command,
        "queued-message.promote-to-steer",
        thread,
    )? {
        return Ok(sequence);
    }
    let projection = run_projection(state, thread)?;
    let queued = queued_runs(&projection)
        .into_iter()
        .find(|run| run["id"] == cmd["queuedRunId"])
        .ok_or("The selected run is no longer queued")?;
    let message = list(&projection, "messages")
        .iter()
        .find(|message| message["id"] == queued["userMessageId"])
        .ok_or("The queued message is unavailable")?;
    if !message["notification"].is_null()
        || !message["delegatedCompletion"].is_null()
        || active_run(&projection)
            .is_none_or(|run| run["modelSelection"] != queued["modelSelection"])
    {
        return Err("Only a compatible queued user message can steer the active turn".into());
    }
    let mut promoted = cmd.clone();
    promoted["messageId"] = message["id"].clone();
    promoted["text"] = message["text"].clone();
    promoted["attachments"] = message["attachments"].clone();
    send_steer(state, &turns, thread, target, &promoted, Some(queued))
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
        "thread.stop" | "run.interrupt" => {
            let seq = stop(state, cmd, false)?.0;
            if (kind == "thread.stop" && cmd["stopDelegatedTasks"] != false)
                || cmd["holdQueue"] == true
            {
                stop_children(
                    state,
                    required(cmd, "threadId")?,
                    required(cmd, "commandId")?,
                );
            }
            seq
        }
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
    let mut dispatch = cmd.clone();
    dispatch["type"] = json!("message.dispatch");
    let cmd = &dispatch;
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
    validate_message_input(
        cmd["text"].as_str().ok_or("text is required")?,
        &cmd["attachments"],
    )?;
    let projection = run_projection(state, thread)?;
    if !projection["thread"]["archivedAt"].is_null() {
        return Err("Thread is archived".into());
    }
    let selection = cmd
        .get("modelSelection")
        .unwrap_or(&projection["thread"]["modelSelection"]);
    crate::orchestration::assert_provider_enabled(
        state,
        required(&projection["thread"], "projectId")?,
        required(selection, "instanceId")?,
    )?;
    let mode = cmd["dispatchMode"]["type"]
        .as_str()
        .unwrap_or("start_immediately");
    let running = active_run(&projection);
    let busy = running.is_some()
        || turns.contains_key(thread)
        || list(&projection, "runs")
            .iter()
            .any(|run| run["status"] == "preparing");
    let status = match mode {
        "defer_start" => "preparing",
        "queue_after_active"
            if busy
                || projection["thread"]["rs3QueueHeld"] == true
                || !queued_runs(&projection).is_empty()
                || limit_holds_queue(
                    &projection,
                    required(selection, "instanceId")?,
                    crate::auth::now_ms(),
                ) =>
        {
            "queued"
        }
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
            if let Some(model) = cmd.get("modelSelection") {
                let run = running.ok_or("The target run is no longer active")?;
                if run["providerInstanceId"] != model["instanceId"] {
                    return Err("A steer must use the active turn's provider instance".into());
                }
                if run["modelSelection"] != *model {
                    let conn = state.db.conn.lock().unwrap();
                    let instance_id = run["providerInstanceId"].as_str().unwrap_or_default();
                    let driver = crate::orchestration_runtime::instance_driver(&conn, instance_id)?;
                    let caps = crate::orchestration_runtime::current_session_capabilities(
                        &conn,
                        thread,
                        instance_id,
                    )?;
                    crate::orchestration_runtime::plan_selection_transition(
                        driver.as_deref(),
                        &run["modelSelection"],
                        model,
                        caps.as_ref(),
                    )?;
                }
            }
            let target = required(&cmd["dispatchMode"], "targetRunId")?;
            return send_steer(state, &turns, thread, target, cmd, None);
        }
        _ => return Err("Invalid dispatch mode".into()),
    };
    let (seq, run) = state
        .db
        .add_user_message(thread, message, cmd, command, status, &now())?;
    if status == "running" {
        {
            let conn = state.db.conn.lock().unwrap();
            set_hold(&conn, thread, false).map_err(error)?;
        }
        spawn(state, thread, &run, &mut turns)?;
    }
    if status == "preparing" && cmd["dispatchMode"]["workspaceStrategy"].is_object() {
        crate::orchestration_prepare::start(state, thread, &run, &run);
    } else if mode == "restart_active" {
        if let Some(active) = turns.get_mut(thread) {
            let active_run = active.run.clone();
            if let Some(stop) = active.stop.take() {
                let _ = stop.send(());
            }
            if let Ok(conn) = state.db.conn.lock() {
                let _ = crate::orchestration_runtime::expire_steers(
                    &conn,
                    thread,
                    &active_run,
                    &now(),
                );
            };
            crate::orchestration_runtime::expire(state, thread, &active_run);
        }
    }
    publish(state, thread, seq);
    if mode == "queue_after_active" && status == "queued" && !busy {
        let _ = resume_next(state, thread, &mut turns, &now());
    }
    Ok(seq)
}

fn previous_conversation(projection: &Value, ordinal: u64, since: u64) -> String {
    let executed: std::collections::HashSet<_> = list(projection, "runs")
        .iter()
        .filter(|run| {
            run["ordinal"]
                .as_u64()
                .is_some_and(|number| number > since && number < ordinal)
                && matches!(run["status"].as_str(), Some("completed" | "interrupted"))
                && !run["startedAt"].is_null()
        })
        .filter_map(|run| run["id"].as_str())
        .collect();
    let mut budget = 60_000usize;
    let mut parts = Vec::new();
    for message in list(projection, "messages").iter().rev() {
        if !message["runId"]
            .as_str()
            .is_some_and(|id| executed.contains(id))
            || !message["notification"].is_null()
            || !message["delegatedCompletion"].is_null()
        {
            continue;
        }
        let role = match message["role"].as_str() {
            Some("user") => "User: ",
            Some("assistant") => "Assistant: ",
            _ => continue,
        };
        let Some(text) = message["text"].as_str().filter(|text| !text.is_empty()) else {
            continue;
        };
        let available = budget.saturating_sub(role.len() + 2);
        if available == 0 {
            break;
        }
        let mut start = text.len().saturating_sub(available);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        budget = available - (text.len() - start);
        parts.push(format!("{role}{}", &text[start..]));
    }
    parts.reverse();
    parts.join("\n\n")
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
    let (context, transfers) = if record["freshContext"] == true {
        (String::new(), Vec::new())
    } else {
        crate::orchestration_lineage::pending_context(state, thread)
    };
    let message_id = required(message, "id")?.to_owned();
    let mut args =
        crate::threads::ProviderTurn::new(state, &projection["thread"], record, message, &context);
    apply_chat_mode_policy(&projection["thread"], &mut args);
    if (args.native.is_none() || args.last_seen_run.is_some()) && record["freshContext"] != true {
        let history = previous_conversation(
            &projection,
            record["ordinal"].as_u64().unwrap_or_default(),
            args.last_seen_run.unwrap_or_default(),
        );
        if !history.is_empty() {
            args.text = format!(
                "Prior conversation in this thread:\n\n{history}\n\n{}",
                args.text
            );
        }
    }
    let (stop, cancel) = oneshot::channel();
    let (control, mut controls) = mpsc::channel(32);
    turns.insert(
        thread.to_owned(),
        ActiveTurn {
            run: run.to_owned(),
            driver: args.driver,
            stop: Some(stop),
            controls: control,
        },
    );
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
        let outcome = match args.driver {
            "codex" => crate::codex_session::run(&state, &thread, args, cancel, controls).await,
            "claudeAgent" => {
                crate::claude_session::run(&state, &thread, args, cancel, controls).await
            }
            driver if crate::providers::OTHER_DRIVERS.contains(&driver) => {
                tokio::select! {
                    _ = cancel => None,
                    reply = crate::providers::run_provider_turn(
                        &state,
                        &thread,
                        &args,
                        &mut controls,
                    ) => Some(reply),
                }
            }
            _ => Some(Err("The selected provider is unavailable".into())),
        };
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
        if seq.is_ok() {
            let mut conn = state.db.conn.lock().unwrap();
            if let Ok(tx) = conn.transaction() {
                let disposition = if status == "completed" {
                    "delivered"
                } else if status == "interrupted" {
                    "disposed"
                } else {
                    "pending"
                };
                let card_status = if status == "completed" {
                    "completed"
                } else {
                    "cancelled"
                };
                if crate::orchestration_delivery::finish_card(
                    &tx,
                    &thread,
                    &message_id,
                    card_status,
                    &time,
                    "",
                )
                .is_ok()
                    && crate::orchestration_delivery::end_delivery(
                        &tx,
                        &thread,
                        &message_id,
                        disposition,
                        &time,
                        "",
                    )
                    .is_ok()
                {
                    let _ = tx.commit();
                }
            };
        }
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

pub(crate) fn activate_queued(state: &Arc<AppState>, thread: &str) -> Result<(), String> {
    let mut turns = state.turns.inner.lock().unwrap();
    if turns.contains_key(thread) {
        return Ok(());
    }
    resume_next(state, thread, &mut turns, &now())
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
        || projection["thread"]["settledOverride"] == "settled"
        || crate::orchestration_commands::epoch(&projection["thread"]["snoozedUntil"])
            .is_some_and(|until| until > crate::auth::now_ms())
        || list(&projection, "runs")
            .iter()
            .any(|run| run["status"] == "preparing")
    {
        return Ok(());
    }
    for run in queued_runs(&projection) {
        let stale_watch = list(&projection, "messages")
            .iter()
            .find(|message| message["id"] == run["userMessageId"])
            .is_some_and(|message| {
                !crate::orchestration_pull_watch::queued_wake_is_current(
                    &projection["thread"],
                    message,
                )
            });
        if stale_watch {
            let seq = {
                let mut conn = state.db.conn.lock().unwrap();
                let tx = conn.transaction().map_err(error)?;
                let cancelled = cancel_queued(&tx, run, time, "")?;
                let seq = crate::db::Database::append_thread_event(
                    &tx,
                    thread,
                    "run.updated",
                    "",
                    time,
                    &cancelled,
                )
                .map_err(error)?;
                tx.commit().map_err(error)?;
                seq
            };
            publish(state, thread, seq);
            continue;
        }
        if limit_holds_queue(
            &projection,
            required(run, "providerInstanceId")?,
            crate::auth::now_ms(),
        ) {
            return Ok(());
        }
        crate::orchestration::assert_provider_enabled(
            state,
            required(&projection["thread"], "projectId")?,
            required(run, "providerInstanceId")?,
        )?;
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
        break;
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
    if force {
        let target = force_stop_target(&projection);
        if requested.is_some() && requested != target.and_then(|run| run["id"].as_str()) {
            return Err("A new turn started, so nothing was force stopped.".into());
        }
    }
    let run = active_run(&projection)
        .filter(|run| requested.is_none() || run["id"].as_str() == requested)
        .or_else(|| {
            list(&projection, "runs").iter().rev().find(|run| {
                run["status"] == "preparing"
                    && (requested.is_none() || run["id"].as_str() == requested)
            })
        })
        .or_else(|| force.then(|| force_stop_target(&projection)).flatten());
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
            if run["status"] == "preparing" {
                crate::orchestration_prepare::item(&tx, run, "interrupted", None, &time, command)?;
            }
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
    let mut signalled = false;
    let mut preparations = state.turns.preparations.lock().unwrap();
    for record in list(&projection, "runs") {
        if let Some(id) = record["id"]
            .as_str()
            .filter(|id| hold || requested == Some(*id))
        {
            if let Some((_, stop)) = preparations.remove(id) {
                signalled |= stop.send(()).is_ok();
            }
        }
    }
    drop(preparations);
    if let Some(run) = run {
        if let Some(stop) = turns
            .get_mut(thread)
            .filter(|turn| run["id"] == turn.run)
            .and_then(|turn| turn.stop.take())
        {
            signalled |= stop.send(()).is_ok();
        }
    }
    publish(state, thread, seq);
    if !hold && !signalled && !turns.contains_key(thread) {
        resume_next(state, thread, &mut turns, &time)?;
    }
    Ok((seq, signalled))
}

pub(crate) async fn stop_workflow(state: &AppState, input: &Value) -> Result<Value, Value> {
    let failure = |reason| {
        json!({"_tag":"OrchestrationV2StopWorkflowError","threadId":input["threadId"],
        "subagentId":input["subagentId"],"reason":reason})
    };
    let thread = required(input, "threadId").map_err(|_| failure("unavailable"))?;
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or_else(|| failure("unavailable"))?;
    let task = list(&projection, "subagents")
        .iter()
        .find(|task| {
            task["id"] == input["subagentId"]
                && task["status"] == "running"
                && task["workflow"].is_object()
        })
        .ok_or_else(|| failure("not-running"))?;
    stop_native_task(state, thread, task)
        .await
        .map_err(failure)?;
    Ok(Value::Null)
}

pub(crate) async fn stop_native_task(
    state: &AppState,
    thread: &str,
    task: &Value,
) -> Result<(), &'static str> {
    if task["driver"] != "claudeAgent" || task["origin"] != "provider_native" {
        return Err("unsupported");
    }
    let task_id = required(&task["nativeTaskRef"], "nativeId").map_err(|_| "unavailable")?;
    let (confirmed, waiting) = oneshot::channel();
    {
        let turns = state.turns.inner.lock().unwrap();
        let turn = turns
            .get(thread)
            .filter(|turn| {
                task["runId"] == turn.run && turn.driver == "claudeAgent" && turn.stop.is_some()
            })
            .ok_or("unavailable")?;
        turn.controls
            .try_send(crate::codex_session::Control::StopTask {
                task_id: task_id.to_owned(),
                confirmed,
            })
            .map_err(|_| "unavailable")?;
    }
    if tokio::time::timeout(std::time::Duration::from_secs(15), waiting)
        .await
        .ok()
        .and_then(Result::ok)
        == Some(true)
    {
        Ok(())
    } else {
        Err("stop-failed")
    }
}

fn stop_children(state: &Arc<AppState>, root: &str, command: &str) {
    let mut pending = vec![root.to_owned()];
    let mut visited = std::collections::HashSet::new();
    while let Some(parent) = pending.pop() {
        if !visited.insert(parent.clone()) {
            continue;
        }
        let Some(projection) = state.db.thread_projection(&parent) else {
            continue;
        };
        for task in list(&projection, "subagents") {
            if task["origin"] != "app_owned" {
                continue;
            }
            let Some(child) = task["childThreadId"].as_str() else {
                continue;
            };
            if visited.contains(child) {
                continue;
            }
            if matches!(
                task["status"].as_str(),
                Some("pending" | "running" | "waiting")
            ) {
                let input = json!({"threadId":child,"type":"thread.stop","commandId":format!("{command}:descendant:{child}"),
                    "stopDelegatedTasks":false});
                let _ = stop(state, &input, false);
            }
            pending.push(child.to_owned());
        }
    }
}

pub(crate) fn force_stop(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    let thread = required(input, "threadId")?;
    let shared = shared_session_threads(state, thread);
    let mut cmd = input.clone();
    cmd["type"] = json!("thread.stop");
    cmd["commandId"] = json!(uuid::Uuid::new_v4().to_string());
    let (_, signalled) = stop(state, &cmd, true)?;
    let outcome = if !shared.is_empty() {
        "shared"
    } else if signalled {
        "releasing"
    } else {
        "released"
    };
    Ok(json!({
        "outcome": outcome,
        "sharedWithThreadIds": shared,
    }))
}

fn shared_session_threads(state: &AppState, thread: &str) -> Vec<String> {
    let conn = state.db.conn.lock().unwrap();
    let Ok(mut statement) = conn.prepare(
        "SELECT DISTINCT other.thread_id FROM orchestration_v2_projection_provider_session_bindings mine
         JOIN orchestration_v2_projection_provider_session_bindings other
           ON other.provider_session_id = mine.provider_session_id
         WHERE mine.thread_id = ?1 AND other.thread_id != ?1
         ORDER BY other.thread_id",
    ) else {
        return Vec::new();
    };
    statement
        .query_map([thread], |row| row.get(0))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

fn apply_chat_mode_policy(thread: &Value, args: &mut crate::threads::ProviderTurn) {
    if thread["mode"] != "chat" {
        return;
    }
    args.runtime_mode = "approval-required".into();
    let policy = "[Mode: Chat — Repository file writes, shell commands, and git operations are disabled. Respond conversationally using attachments and inline artifacts only.]";
    if !args.text.starts_with(policy) {
        args.text = format!("{policy}\n\n{}", args.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn restart_commits_queue_head_and_release_with_the_message() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, first) = db
            .add_user_message("t", "m1", &json!({"text":"First"}), "first", "queued", now)
            .unwrap();
        set_hold(&db.conn.lock().unwrap(), "t", true).unwrap();
        let (_, replacement) = db
            .add_user_message(
                "t",
                "m2",
                &json!({"text":"Replace",
            "dispatchMode":{"type":"restart_active"}}),
                "replacement",
                "queued",
                now,
            )
            .unwrap();
        let (_, last) = db
            .add_user_message("t", "m3", &json!({"text":"Last"}), "last", "queued", now)
            .unwrap();
        let projection = db.thread_projection("t").unwrap();
        let ids: Vec<_> = queued_runs(&projection)
            .iter()
            .map(|run| run["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![replacement, first, last]);
        assert_eq!(projection["thread"]["rs3QueueHeld"], false);
    }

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
        let projection = json!({"runs":[
            {"id":"run-done","status":"completed","ordinal":1},
            {"id":"run-live","status":"running","ordinal":2},
            {"id":"run-queued","status":"queued","ordinal":3}
        ]});
        assert_eq!(
            force_stop_target(&projection).and_then(|run| run["id"].as_str()),
            Some("run-live")
        );
        let settled = json!({"runs":[
            {"id":"run-done","status":"completed","ordinal":1},
            {"id":"run-queued","status":"queued","ordinal":2}
        ]});
        assert_eq!(
            force_stop_target(&settled).and_then(|run| run["id"].as_str()),
            Some("run-done")
        );
    }

    #[test]
    fn chat_mode_policy_downgrades_runtime_mode_and_adds_guard() {
        let mut turn = crate::threads::ProviderTurn {
            run: "r1".into(),
            driver: "codex",
            instance: "codex".into(),
            model: None,
            effort: None,
            cwd: ".".into(),
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
            text: "Write a poem".into(),
            native: None,
            last_seen_run: None,
            disabled_skills: Vec::new(),
            message: json!({}),
        };
        apply_chat_mode_policy(&json!({ "mode": "code" }), &mut turn);
        assert_eq!(turn.runtime_mode, "full-access");
        assert_eq!(turn.text, "Write a poem");

        apply_chat_mode_policy(&json!({ "mode": "chat" }), &mut turn);
        assert_eq!(turn.runtime_mode, "approval-required");
        assert!(turn.text.starts_with("[Mode: Chat"));
        let once = turn.text.clone();
        apply_chat_mode_policy(&json!({ "mode": "chat" }), &mut turn);
        assert_eq!(turn.text, once);
    }
}
