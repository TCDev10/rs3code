use crate::orchestration::{assert_provider_enabled, list, required};
use crate::orchestration_commands::{lookup_receipt, receipt};
use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn error(error: rusqlite::Error) -> String {
    error.to_string()
}

pub(crate) fn write_task(
    tx: &Connection,
    task: &Value,
    command: &str,
    time: &str,
) -> Result<i64, String> {
    let thread = required(task, "threadId")?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_subagents
           (subagent_id,thread_id,run_id,parent_node_id,provider,child_thread_id,origin,status,started_at,completed_at,updated_at,payload_json,driver,provider_instance_id,completion_delivery_state)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?5,?13,?14)
         ON CONFLICT(subagent_id) DO UPDATE SET status=excluded.status,started_at=excluded.started_at,
            completed_at=excluded.completed_at,updated_at=excluded.updated_at,payload_json=excluded.payload_json,
            completion_delivery_state=excluded.completion_delivery_state",
        params![task["id"].as_str(),thread,task["runId"].as_str(),task["parentNodeId"].as_str(),task["driver"].as_str(),
            task["childThreadId"].as_str(),task["origin"].as_str(),task["status"].as_str(),task["startedAt"].as_str(),
            task["completedAt"].as_str(),time,task.to_string(),task["providerInstanceId"].as_str(),task["completionDelivery"]["state"].as_str()],
    ).map_err(error)?;
    crate::db::Database::append_thread_event(tx, thread, "subagent.updated", command, time, task)
        .map_err(error)
}

fn publish(state: &AppState, thread: &str, seq: i64) {
    crate::threads::publish_shell(state, thread, seq);
    crate::threads::publish_thread(state, thread);
}

fn start(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let parent_id = required(cmd, "parentThreadId")?;
    let command = required(cmd, "commandId")?;
    let kind = "delegated_task.request";
    let _launch = state.turns.launch.lock().unwrap();
    let parent = state
        .db
        .thread_projection(parent_id)
        .ok_or("Parent thread not found")?;
    let thread = &parent["thread"];
    let run_id = required(cmd, "parentRunId")?;
    let node_id = required(cmd, "parentNodeId")?;
    let digest = format!("{:x}", Sha256::digest(command.as_bytes()));
    let task_id = format!("node:rs3:delegate:{digest}");
    let child_id = format!("thread:rs3:delegate:{digest}");
    let replayed = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, parent_id)?;
    let seq = if let Some(seq) = replayed {
        seq
    } else {
        if !thread["archivedAt"].is_null()
            || !list(&parent, "runs").iter().any(|run| {
                run["id"] == run_id
                    && matches!(
                        run["status"].as_str(),
                        Some("starting" | "running" | "waiting")
                    )
            })
        {
            return Err("Parent run is no longer active".into());
        }
        if !list(&parent, "nodes")
            .iter()
            .any(|node| node["id"] == node_id && node["runId"] == run_id)
        {
            return Err("Parent node does not belong to the run".into());
        }
        let title: String = cmd["title"]
            .as_str()
            .unwrap_or(required(cmd, "task")?)
            .chars()
            .take(100)
            .collect();
        let selection = &cmd["modelSelection"];
        let instance = required(selection, "instanceId")?;
        assert_provider_enabled(state, required(thread, "projectId")?, instance)?;
        let time = crate::threads::now();
        let workspace = if let Some(strategy) = cmd.get("workspaceStrategy") {
            let project = state
                .db
                .project(required(thread, "projectId")?)
                .ok_or("Project not found")?;
            crate::orchestration_workspace::prepare(state, &child_id, &project, strategy)?
        } else {
            crate::orchestration_workspace::Workspace {
                branch: thread["branch"].clone(),
                path: thread["worktreePath"].clone(),
                tracked: thread["rs3TrackedWorktrees"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            }
        };
        let child = json!({
            "id":child_id,"title":title,"projectId":thread["projectId"],"providerInstanceId":instance,
            "modelSelection":selection,"runtimeMode":required(cmd,"runtimeMode")?,"interactionMode":required(cmd,"interactionMode")?,
            "branch":workspace.branch,"worktreePath":workspace.path,"rs3TrackedWorktrees":workspace.tracked,"activeProviderThreadId":null,"createdBy":"agent",
            "creationSource":"server","lineage":{"parentThreadId":parent_id,"relationshipToParent":"subagent","rootThreadId":thread["lineage"]["rootThreadId"].as_str().unwrap_or(parent_id)},
            "forkedFrom":{"type":"node","nodeId":task_id},"createdAt":time,"updatedAt":time,
            "archivedAt":null,"deletedAt":null,"settledAt":null,"settledOverride":null,"lastVisitedAt":null,
        });
        let task = json!({
            "id":task_id,"threadId":parent_id,"runId":run_id,"parentNodeId":node_id,"origin":"app_owned",
            "createdBy":"agent","driver":crate::orchestration::provider_driver(state,instance),"providerInstanceId":instance,"providerThreadId":null,
            "childThreadId":child_id,"nativeTaskRef":null,"prompt":required(cmd,"task")?,"title":title,
            "model":required(selection,"model")?,"modelSelection":selection,
            "completionWake":cmd["completionWake"].as_str().unwrap_or("settled_only"),
            "status":"running","result":null,"startedAt":time,"completedAt":null,"updatedAt":time,
        });
        let mut connection = state.db.conn.lock().unwrap();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        crate::db::Database::insert_thread(&tx, &child, &child_id, &time)?;
        crate::db::Database::append_thread_event(
            &tx,
            &child_id,
            "thread.created",
            command,
            &time,
            &child,
        )
        .map_err(error)?;
        write_task(&tx, &task, command, &time)?;
        let message =
            json!({"text":required(cmd,"task")?,"creationSource":"server","attachments":[]});
        let (seq, _) = crate::db::Database::insert_user_turn(
            &tx,
            &child,
            &child_id,
            &format!("message:rs3:delegate:{digest}"),
            &message,
            command,
            "queued",
            &time,
        )?;
        receipt(&tx, command, kind, parent_id, &time, seq)?;
        tx.commit().map_err(error)?;
        seq
    };
    crate::orchestration_runs::activate_queued(state, &child_id)?;
    publish(state, &child_id, seq);
    publish(state, parent_id, seq);
    Ok(seq)
}

fn update(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let kind = required(cmd, "type")?;
    let thread = if kind == "subagent.stop" {
        required(cmd, "threadId")?
    } else {
        required(cmd, "parentThreadId")?
    };
    let task_id = if kind == "subagent.stop" {
        required(cmd, "subagentId")?
    } else {
        required(cmd, "taskId")?
    };
    let command = required(cmd, "commandId")?;
    if let Some(seq) = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, thread)? {
        return Ok(seq);
    }
    if matches!(
        kind,
        "delegated_task.completion-delivery.acknowledge"
            | "delegated_task.completion-delivery.dispose"
    ) {
        let now = crate::threads::now();
        let sequence = {
            let mut conn = state.db.conn.lock().unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(error)?;
            if let Some(sequence) = lookup_receipt(&tx, command, kind, thread)? {
                return Ok(sequence);
            }
            let disposition = if kind.ends_with("acknowledge") {
                "acknowledged"
            } else {
                "disposed"
            };
            let sequence = crate::orchestration_delivery::resolve(
                &tx,
                thread,
                task_id,
                disposition,
                cmd["observedByRunId"].clone(),
                &now,
                command,
            )?;
            receipt(&tx, command, kind, thread, &now, sequence)?;
            tx.commit().map_err(error)?;
            sequence
        };
        publish(state, thread, sequence);
        let _ = crate::orchestration_runs::activate_queued(state, thread);
        return Ok(sequence);
    }
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let mut task = list(&projection, "subagents")
        .iter()
        .find(|task| {
            task["id"] == task_id
                && (task["origin"] == "app_owned"
                    || (kind == "subagent.stop" && task["origin"] == "provider_native"))
        })
        .cloned()
        .ok_or("Delegated task was not found")?;
    let time = crate::threads::now();
    if kind == "subagent.stop" {
        if task["runId"] != cmd["runId"]
            || !matches!(
                task["status"].as_str(),
                Some("pending" | "running" | "waiting")
            )
        {
            return Err("The delegated task is no longer running".into());
        }
        if task["origin"] == "provider_native" {
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
            runtime
                .block_on(crate::orchestration_runs::stop_native_task(
                    state, thread, &task,
                ))
                .map_err(|reason| format!("Claude task could not be stopped ({reason})"))?;
        } else {
            let child = required(&task, "childThreadId")?;
            crate::orchestration_runs::command(
                state,
                &json!({"type":"thread.stop","threadId":child,"commandId":format!("{command}:child-stop")}),
            )?;
            task["completionDelivery"] = json!({"state":"disposed","observedByRunId":null});
        }
        task["status"] = json!("interrupted");
        task["completedAt"] = json!(time);
    } else if kind == "delegated_task.wake-policy" {
        let policy = required(cmd, "completionWake")?;
        if !matches!(policy, "always" | "settled_only") {
            return Err("Invalid completion wake policy".into());
        }
        if task["completionWake"] == policy {
            return Err("Delegated task already has that wake policy".into());
        }
        task["completionWake"] = json!(policy);
    }
    task["updatedAt"] = json!(time);
    let seq = {
        let mut connection = state.db.conn.lock().unwrap();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(seq) = lookup_receipt(&tx, command, kind, thread)? {
            return Ok(seq);
        }
        let current = crate::orchestration_delivery::task(&tx, thread, task_id)?
            .ok_or("Delegated task was not found")?;
        if kind == "delegated_task.wake-policy" {
            task = current;
            task["completionWake"] = cmd["completionWake"].clone();
            task["updatedAt"] = json!(time);
        } else if matches!(current["status"].as_str(), Some("completed" | "failed")) {
            task = current;
            crate::orchestration_delivery::resolve(
                &tx,
                thread,
                task_id,
                "disposed",
                Value::Null,
                &time,
                command,
            )?;
            task = crate::orchestration_delivery::task(&tx, thread, task_id)?.unwrap_or(task);
        }
        let mut seq = write_task(&tx, &task, command, &time)?;
        if kind == "delegated_task.wake-policy" {
            if task["completionWake"] == "always"
                && matches!(
                    task["status"].as_str(),
                    Some("completed" | "failed" | "interrupted" | "cancelled")
                )
            {
                if let Some(parent) = task["runId"].as_str() {
                    let parent_live: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                              WHERE thread_id=?1 AND run_id=?2
                                AND status NOT IN ('completed','failed','interrupted','cancelled','rolled_back'))",
                            params![thread, parent],
                            |row| row.get(0),
                        )
                        .unwrap_or(false);
                    if parent_live {
                        seq = crate::orchestration_delivery::sweep(
                            &tx, thread, parent, &time, command,
                        )?
                        .unwrap_or(seq);
                    }
                }
            }
        }
        receipt(&tx, command, kind, thread, &time, seq)?;
        tx.commit().map_err(error)?;
        seq
    };
    publish(state, thread, seq);
    if kind == "delegated_task.wake-policy" {
        let _ = crate::orchestration_runs::activate_queued(state, thread);
    }
    Ok(seq)
}

pub(crate) fn reconcile(state: &Arc<AppState>, thread: &str, parent: &str) -> Result<(), String> {
    let now = crate::threads::now();
    let sequence = {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let seq = crate::orchestration_delivery::sweep(&tx, thread, parent, &now, "")?;
        tx.commit().map_err(error)?;
        seq
    };
    if let Some(sequence) = sequence {
        publish(state, thread, sequence);
        let _ = crate::orchestration_runs::activate_queued(state, thread);
    }
    Ok(())
}

pub(crate) fn finished(
    state: &Arc<AppState>,
    child: &str,
    status: &str,
    result: Option<&str>,
    time: &str,
) {
    let update = || -> Result<Option<(String, String, i64)>, String> {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let raw:Option<String>=tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_subagents
             WHERE child_thread_id=?1 AND origin='app_owned' AND status IN ('pending','running','waiting')",
            [child],|row|row.get(0)).optional().map_err(error)?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut task: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let (thread, parent) = (
            required(&task, "threadId")?.to_owned(),
            required(&task, "runId")?.to_owned(),
        );
        task["status"] = json!(status);
        task["result"] = json!(result);
        task["completedAt"] = json!(time);
        task["updatedAt"] = json!(time);
        if task["completionDelivery"].is_null() {
            task["completionDelivery"] = json!({"state":if status == "interrupted" {"disposed"} else {"pending"},"observedByRunId":null});
        }
        let sequence = write_task(&tx, &task, "", time)?;
        tx.commit().map_err(error)?;
        Ok(Some((thread, parent, sequence)))
    };
    if let Ok(Some((thread, parent, sequence))) = update() {
        publish(state, &thread, sequence);
        let _ = reconcile(state, &thread, &parent);
    }
    reconcile_pending(state, Some(child));
}

pub(crate) fn reconcile_pending(state: &Arc<AppState>, filter: Option<&str>) {
    let pending = crate::orchestration_delivery::recover_pending(&state.db.conn.lock().unwrap())
        .unwrap_or_default();
    for (thread, parent) in pending {
        if filter.is_none_or(|filter| thread == filter) {
            let _ = reconcile(state, &thread, &parent);
        }
    }
}

fn accept_notification(state: &Arc<AppState>, cmd: &Value) -> Result<i64, String> {
    let thread = required(cmd, "threadId")?;
    let message = required(cmd, "messageId")?;
    let command = required(cmd, "commandId")?;
    let kind = "notification.delivery.accept";
    let now = crate::threads::now();
    let sequence = {
        let mut conn = state.db.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(sequence) = lookup_receipt(&tx, command, kind, thread)? {
            return Ok(sequence);
        }
        let sequence = crate::orchestration_delivery::accept(&tx, thread, message, &now, command)?
            .unwrap_or(crate::orchestration_commands::sequence(&tx).map_err(error)?);
        receipt(&tx, command, kind, thread, &now, sequence)?;
        tx.commit().map_err(error)?;
        sequence
    };
    publish(state, thread, sequence);
    reconcile_pending(state, Some(thread));
    Ok(sequence)
}

pub(crate) fn command(state: &Arc<AppState>, cmd: &Value) -> Result<Option<i64>, String> {
    let seq = match required(cmd, "type")? {
        "delegated_task.request" => start(state, cmd)?,
        "notification.delivery.accept" => accept_notification(state, cmd)?,
        "delegated_task.wake-policy"
        | "delegated_task.completion-delivery.acknowledge"
        | "delegated_task.completion-delivery.dispose"
        | "subagent.stop" => update(state, cmd)?,
        _ => return Ok(None),
    };
    Ok(Some(seq))
}
