use crate::db::Database;
use crate::threads::now;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

#[derive(Clone, Copy)]
pub(super) enum Record {
    Run,
    NewRun,
    Node,
    Message,
    Item,
    Plan,
    Request,
    Session,
    Thread,
    Turn,
    Attempt,
    Subagent,
}

pub(super) fn write(
    db: &Database,
    thread: &str,
    command: Option<&Value>,
    update: impl FnOnce(&Connection, &str, &mut i64) -> rusqlite::Result<()>,
) -> Result<i64, String> {
    let mut conn = db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let timestamp = now();
    let command_id = command.map(|c| field(c, "commandId")).unwrap_or("");
    let write = || -> rusqlite::Result<i64> {
        let mut sequence = 0;
        update(&tx, &timestamp, &mut sequence)?;
        if sequence == 0 {
            sequence = tx.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
                [],
                |r| r.get(0),
            )?;
        } else {
            tx.execute(
                "UPDATE orchestration_v2_projection_threads SET updated_at = ?2, payload_json = json_set(payload_json, '$.updatedAt', ?2) WHERE thread_id = ?1",
                params![thread, timestamp],
            )?;
        }
        if !command_id.is_empty() {
            tx.execute(
                "INSERT INTO orchestration_v2_command_receipts (command_id, thread_id, command_type, accepted_at, result_sequence, status) VALUES (?1, ?2, ?3, ?4, ?5, 'accepted')",
                params![command_id, thread, command.map(|c| field(c, "type")), timestamp, sequence],
            )?;
        }
        Ok(sequence)
    };
    let sequence = write().map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(sequence)
}

pub(super) fn receipt(db: &Database, thread: &str, command: &Value) -> Result<Option<i64>, String> {
    let id = field(command, "commandId");
    if id.is_empty() {
        return Ok(None);
    }
    let conn = db.conn.lock().unwrap();
    let prior = conn.query_row(
        "SELECT thread_id, command_type, result_sequence FROM orchestration_v2_command_receipts WHERE command_id = ?1",
        [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?)),
    ).optional().map_err(|e| e.to_string())?;
    match prior {
        Some((owner, kind, sequence)) if owner == thread && kind == field(command, "type") => {
            Ok(Some(sequence))
        }
        Some(_) => Err("Command id is already in use".into()),
        None => Ok(None),
    }
}

pub(super) fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

pub(super) fn persist(
    conn: &Connection,
    thread: &str,
    record: Record,
    value: &mut Value,
    now: &str,
    command: &str,
    sequence: &mut i64,
) -> rusqlite::Result<()> {
    let id = field(value, "id").to_owned();
    let existing_item_ordinal =
        || {
            conn.query_row(
        "SELECT ordinal FROM orchestration_v2_projection_turn_items WHERE turn_item_id = ?1",
        [&id], |r| r.get::<_, i64>(0),
    ).optional()
        };
    if matches!(record, Record::Item) {
        value["ordinal"] =
            json!(existing_item_ordinal()?
                .unwrap_or_else(|| Database::next_turn_ordinal(conn, thread)));
    }
    let body = value.to_string();
    let status = field(value, "status");
    let run = value["runId"].as_str();
    let node = value["nodeId"].as_str();
    let provider_thread = value["providerThreadId"].as_str();
    let provider_turn = value["providerTurnId"].as_str();
    let instance = value["providerInstanceId"].as_str();
    let started = value["startedAt"].as_str();
    let completed = value["completedAt"].as_str();
    let kind = field(value, "kind");

    let event = match record {
        Record::Run | Record::NewRun => {
            conn.execute("INSERT INTO orchestration_v2_projection_runs (run_id,thread_id,ordinal,provider,provider_thread_id,status,requested_at,completed_at,payload_json,provider_instance_id)
                VALUES (?1,?2,?3,'codex',?4,?5,?6,?7,?8,?9) ON CONFLICT(run_id) DO UPDATE SET provider_thread_id=excluded.provider_thread_id,status=excluded.status,completed_at=excluded.completed_at,payload_json=excluded.payload_json",
                params![id,thread,value["ordinal"].as_i64(),provider_thread,status,field(value,"requestedAt"),completed,body,instance])?;
            if matches!(record, Record::NewRun) {
                "run.created"
            } else {
                "run.updated"
            }
        }
        Record::Node => {
            conn.execute("INSERT INTO orchestration_v2_projection_nodes (node_id,thread_id,run_id,parent_node_id,root_node_id,kind,status,provider_thread_id,provider_turn_id,runtime_request_id,started_at,completed_at,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13) ON CONFLICT(node_id) DO UPDATE SET status=excluded.status,provider_thread_id=excluded.provider_thread_id,provider_turn_id=excluded.provider_turn_id,started_at=excluded.started_at,completed_at=excluded.completed_at,payload_json=excluded.payload_json",
                params![id,thread,run,value["parentNodeId"].as_str(),field(value,"rootNodeId"),kind,status,provider_thread,provider_turn,value["runtimeRequestId"].as_str(),started,completed,body])?;
            "node.updated"
        }
        Record::Message => {
            conn.execute("INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json,search_text)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(message_id) DO UPDATE SET run_id=excluded.run_id,node_id=excluded.node_id,streaming=excluded.streaming,updated_at=excluded.updated_at,payload_json=excluded.payload_json,search_text=excluded.search_text",
                params![id,thread,run,node,field(value,"role"),value["streaming"].as_bool().unwrap_or(false),field(value,"createdAt"),now,body,field(value,"text")])?;
            "message.updated"
        }
        Record::Item => {
            let ordinal = value["ordinal"].as_i64();
            conn.execute("INSERT INTO orchestration_v2_projection_turn_items (turn_item_id,thread_id,run_id,node_id,provider_thread_id,provider_turn_id,ordinal,type,status,updated_at,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(turn_item_id) DO UPDATE SET run_id=excluded.run_id,node_id=excluded.node_id,provider_thread_id=excluded.provider_thread_id,provider_turn_id=excluded.provider_turn_id,status=excluded.status,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![id,thread,run,node,provider_thread,provider_turn,ordinal,field(value,"type"),status,now,body])?;
            conn.execute("INSERT INTO orchestration_v2_turn_item_positions (thread_id,turn_item_id,ordinal) VALUES (?1,?2,?3) ON CONFLICT DO NOTHING", params![thread,id,ordinal])?;
            "turn-item.updated"
        }
        Record::Plan => {
            conn.execute("INSERT INTO orchestration_v2_projection_plans (plan_id,thread_id,run_id,node_id,kind,status,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(plan_id) DO UPDATE SET status=excluded.status,payload_json=excluded.payload_json",
                params![id,thread,run,node,kind,status,body])?;
            "plan.updated"
        }
        Record::Request => {
            conn.execute("INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id,thread_id,node_id,provider_turn_id,kind,status,created_at,resolved_at,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(runtime_request_id) DO UPDATE SET status=excluded.status,resolved_at=excluded.resolved_at,payload_json=excluded.payload_json",
                params![id,thread,node,provider_turn,kind,status,field(value,"createdAt"),value["resolvedAt"].as_str(),body])?;
            "runtime-request.updated"
        }
        Record::Session => {
            conn.execute("INSERT INTO orchestration_v2_projection_provider_sessions (provider_session_id,thread_id,provider,status,model,updated_at,payload_json,driver,provider_instance_id)
                VALUES (?1,?2,'codex',?3,?4,?5,?6,'codex',?7) ON CONFLICT(provider_session_id) DO UPDATE SET status=excluded.status,model=excluded.model,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![id,thread,status,value["model"].as_str(),now,body,instance])?;
            conn.execute("INSERT INTO orchestration_v2_projection_provider_session_bindings VALUES (?1,?2) ON CONFLICT DO NOTHING",params![id,thread])?;
            "provider-session.updated"
        }
        Record::Thread => {
            conn.execute("INSERT INTO orchestration_v2_projection_provider_threads (provider_thread_id,thread_id,provider,provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json,driver,provider_instance_id)
                VALUES (?1,?2,'codex',?3,?4,?5,?6,?7,?8,'codex',?9) ON CONFLICT(provider_thread_id) DO UPDATE SET provider_session_id=excluded.provider_session_id,status=excluded.status,last_run_ordinal=excluded.last_run_ordinal,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![id,thread,value["providerSessionId"].as_str(),status,value["firstRunOrdinal"].as_i64(),value["lastRunOrdinal"].as_i64(),now,body,instance])?;
            "provider-thread.updated"
        }
        Record::Turn => {
            conn.execute("INSERT INTO orchestration_v2_projection_provider_turns (provider_turn_id,thread_id,provider_thread_id,node_id,run_attempt_id,ordinal,status,started_at,completed_at,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(provider_turn_id) DO UPDATE SET status=excluded.status,started_at=excluded.started_at,completed_at=excluded.completed_at,payload_json=excluded.payload_json",
                params![id,thread,provider_thread,node,value["runAttemptId"].as_str(),value["ordinal"].as_i64(),status,started,completed,body])?;
            "provider-turn.updated"
        }
        Record::Attempt => {
            conn.execute("INSERT INTO orchestration_v2_projection_run_attempts (attempt_id,thread_id,run_id,attempt_ordinal,root_node_id,provider,provider_thread_id,provider_turn_id,status,payload_json,provider_instance_id)
                VALUES (?1,?2,?3,?4,?5,'codex',?6,?7,?8,?9,?10) ON CONFLICT(attempt_id) DO UPDATE SET status=excluded.status,provider_turn_id=excluded.provider_turn_id,payload_json=excluded.payload_json",
                params![id,thread,run,value["attemptOrdinal"].as_i64(),field(value,"rootNodeId"),provider_thread,provider_turn,status,body,instance])?;
            "run-attempt.updated"
        }
        Record::Subagent => {
            conn.execute("INSERT INTO orchestration_v2_projection_subagents (subagent_id,thread_id,run_id,parent_node_id,provider,provider_thread_id,child_thread_id,origin,status,started_at,completed_at,updated_at,payload_json,driver,provider_instance_id)
                VALUES (?1,?2,?3,?4,'codex',?5,NULL,'provider_native',?6,?7,?8,?9,?10,'codex',?11) ON CONFLICT(subagent_id) DO UPDATE SET status=excluded.status,completed_at=excluded.completed_at,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![id,thread,run,field(value,"parentNodeId"),provider_thread,status,started,completed,now,body,instance])?;
            "subagent.updated"
        }
    };
    *sequence = Database::append_thread_event(conn, thread, event, command, now, value)?;
    Ok(())
}

pub(super) fn records(db: &Database, thread: &str, sql: &str) -> Result<Vec<Value>, String> {
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([thread], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        let payload = row.map_err(|e| e.to_string())?;
        serde_json::from_str(&payload).map_err(|e| e.to_string())
    })
    .collect()
}

pub(crate) fn enrich_shell(conn: &Connection, thread: &str, shell: &mut Map<String, Value>) {
    if let Ok(request) = conn.query_row(
        "SELECT json_object('id',runtime_request_id,'kind',kind,'createdAt',created_at) FROM orchestration_v2_projection_runtime_requests WHERE thread_id=?1 AND status='pending' ORDER BY created_at LIMIT 1",
        [thread], |r| r.get::<_, String>(0),
    ).optional() {
        shell.insert("pendingRuntimeRequest".into(), request.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or(Value::Null));
    }
    if let Ok(Some(active)) = conn.query_row(
        "SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting') ORDER BY ordinal DESC LIMIT 1",
        [thread], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?)),
    ).optional() {
        shell.insert("activeRunId".into(), json!(active.0));
        shell.insert("status".into(), json!(active.1));
    }
    if let Ok(has_plan) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_plans WHERE thread_id=?1 AND kind='proposed_plan' AND status='active')",
        [thread], |r| r.get::<_, bool>(0),
    ) {
        shell.insert("hasActionableProposedPlan".into(), json!(has_plan));
    }
}

pub(crate) fn recover(db: &Database) {
    let mut conn = db.conn.lock().unwrap();
    let Ok(tx) = conn.transaction() else {
        return;
    };
    let now = now();
    let recover = || -> rusqlite::Result<()> {
        let eligible="SELECT thread_id FROM orchestration_v2_projection_threads WHERE default_provider='codex' OR active_provider_thread_id LIKE 'provider-thread:codex:%'";
        let interrupted="SELECT thread_id FROM orchestration_v2_projection_runs WHERE provider='codex' AND status IN ('starting','running','waiting')";
        tx.execute(&format!("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$._codexQueueHeld',json('true')) WHERE thread_id IN ({interrupted})"),[])?;
        tx.execute(&format!("UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.queueHeld',json('true')) WHERE status='queued' AND thread_id IN ({interrupted})"),[])?;
        for (table, statuses, columns) in [
            (
                "runs",
                "'starting','running','waiting'",
                ", completed_at=?1",
            ),
            ("nodes", "'running','waiting'", ", completed_at=?1"),
            ("provider_turns", "'running','pending'", ", completed_at=?1"),
            ("run_attempts", "'running'", ""),
            (
                "subagents",
                "'pending','running','waiting'",
                ", completed_at=?1",
            ),
        ] {
            tx.execute(&format!("UPDATE orchestration_v2_projection_{table}
                SET status='interrupted',payload_json=json_set(payload_json,'$.status','interrupted','$.completedAt',?1){columns}
                WHERE status IN ({statuses}) AND thread_id IN ({eligible})"),[&now])?;
        }
        tx.execute(&format!("UPDATE orchestration_v2_projection_runtime_requests
            SET status='expired',resolved_at=?1,payload_json=json_set(payload_json,'$.status','expired','$.resolvedAt',?1,
                '$.responseCapability',json_object('type','not_resumable','reason','Codex process was restarted'))
            WHERE status='pending' AND thread_id IN ({eligible})"),[&now])?;
        tx.execute(&format!("UPDATE orchestration_v2_projection_turn_items
            SET status='interrupted',updated_at=?1,payload_json=json_patch(payload_json,json_object(
                'status','interrupted','completedAt',?1,'updatedAt',?1,
                'streaming',CASE WHEN json_type(payload_json,'$.streaming') IS NOT NULL THEN json('false') END))
            WHERE status IN ('running','waiting','pending') AND thread_id IN ({eligible})"),[&now])?;
        tx.execute(
            &format!(
                "UPDATE orchestration_v2_projection_messages SET streaming=0,updated_at=?1,
            payload_json=json_set(payload_json,'$.streaming',json('false'),'$.updatedAt',?1)
            WHERE streaming=1 AND thread_id IN ({eligible})"
            ),
            [&now],
        )?;
        tx.execute("UPDATE orchestration_v2_projection_provider_sessions SET status='stopped',updated_at=?1,
            payload_json=json_set(payload_json,'$.status','stopped','$.updatedAt',?1)
            WHERE provider='codex' AND status!='stopped'",[&now])?;
        tx.execute("UPDATE orchestration_v2_projection_provider_threads SET status='not_loaded',provider_session_id=NULL,updated_at=?1,
            payload_json=json_set(payload_json,'$.status','not_loaded','$.providerSessionId',NULL,'$.updatedAt',?1)
            WHERE provider='codex' AND status IN ('idle','active')",[&now])?;
        Ok(())
    };
    if recover().is_ok() {
        let _ = tx.commit();
    }
}
