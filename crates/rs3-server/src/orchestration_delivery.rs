use crate::db::Database;
use crate::orchestration::{list, required};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

fn read(
    conn: &Connection,
    query: &str,
    args: impl rusqlite::Params,
) -> Result<Option<Value>, String> {
    let raw: Option<String> = conn
        .query_row(query, args, |row| row.get(0))
        .optional()
        .map_err(sql)?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(|error| error.to_string()))
        .transpose()
}

pub(crate) fn task(conn: &Connection, thread: &str, id: &str) -> Result<Option<Value>, String> {
    read(conn,"SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1 AND subagent_id=?2",params![thread,id])
}

fn run(conn: &Connection, thread: &str, id: &str) -> Result<Option<Value>, String> {
    read(conn,"SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",params![thread,id])
}

fn message(conn: &Connection, thread: &str, id: &str) -> Result<Option<Value>, String> {
    read(conn,"SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND message_id=?2",params![thread,id])
}

fn thread_row(conn: &Connection, thread: &str) -> Result<Option<Value>, String> {
    read(conn,"SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",[thread])
}

fn state(task: &Value) -> &str {
    task["completionDelivery"]["state"]
        .as_str()
        .unwrap_or_default()
}

fn terminal(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
    )
}

fn mark(
    conn: &Connection,
    task: &mut Value,
    status: &str,
    observer: Value,
    now: &str,
    command: &str,
) -> Result<i64, String> {
    task["completionDelivery"] = json!({"state":status,"observedByRunId":observer});
    task["updatedAt"] = json!(now);
    crate::orchestration_delegation::write_task(conn, task, command, now)
}

fn parent_tasks(conn: &Connection, thread: &str, parent: &str) -> Result<Vec<Value>, String> {
    let mut statement = conn.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1 AND run_id=?2
           AND origin='app_owned' ORDER BY updated_at,subagent_id").map_err(sql)?;
    let rows = statement
        .query_map(params![thread, parent], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    rows.map(|row| serde_json::from_str(&row.map_err(sql)?).map_err(|error| error.to_string()))
        .collect()
}

fn write_cohort(
    conn: &Connection,
    parent: &mut Value,
    cohort: Value,
    now: &str,
    command: &str,
) -> Result<i64, String> {
    parent["delegatedCompletion"] = cohort;
    let thread = required(parent, "threadId")?;
    conn.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=?3 WHERE thread_id=?1 AND run_id=?2",
        params![thread,required(parent,"id")?,parent.to_string()]).map_err(sql)?;
    Database::append_thread_event(conn, thread, "run.updated", command, now, parent).map_err(sql)
}

fn delivery_text(conn: &Connection, thread: &str, ids: &[Value]) -> Result<String, String> {
    let mut text = String::new();
    for id in ids.iter().filter_map(Value::as_str) {
        let Some(task) = task(conn, thread, id)? else {
            continue;
        };
        let title = task["title"].as_str().unwrap_or("Delegated task");
        let status = task["status"].as_str().unwrap_or("finished");
        let result = task["result"].as_str().unwrap_or_default();
        let detail = format!("{title} ({status})\n{result}\n\n");
        let mut end = detail.len().min(16_000usize.saturating_sub(text.len()));
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        text.push_str(&detail[..end]);
        if text.len() >= 15_997 {
            break;
        }
    }
    Ok(text)
}

fn edit_delivery(
    conn: &Connection,
    thread: &str,
    message: &mut Value,
    ids: &[Value],
    now: &str,
    command: &str,
) -> Result<i64, String> {
    let id = required(message, "id")?.to_owned();
    message["text"] = json!(delivery_text(conn, thread, ids)?);
    message["delegatedCompletion"]["taskIds"] = json!(ids);
    message["updatedAt"] = json!(now);
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET updated_at=?3,payload_json=?4 WHERE thread_id=?1 AND message_id=?2",
        params![thread,id,now,message.to_string()]).map_err(sql)?;
    conn.execute(
        "UPDATE orchestration_v2_projection_turn_items SET updated_at=?3,
          payload_json=CASE WHEN type='notification'
              THEN json_set(payload_json,'$.detail',?4,'$.source.taskIds',json(?5),'$.updatedAt',?3)
              ELSE json_set(payload_json,'$.text',?4,'$.updatedAt',?3) END
          WHERE thread_id=?1 AND turn_item_id=?2",
        params![
            thread,
            format!("turn-item:message:{id}"),
            now,
            message["text"].as_str(),
            json!(ids).to_string()
        ],
    )
    .map_err(sql)?;
    Database::append_thread_event(conn, thread, "message.updated", command, now, message)
        .map_err(sql)
}

pub(crate) fn sweep(
    conn: &Connection,
    thread: &str,
    parent_id: &str,
    now: &str,
    command: &str,
) -> Result<Option<i64>, String> {
    let Some(thread_record) = thread_row(conn, thread)? else {
        return Ok(None);
    };
    let Some(mut parent) = run(conn, thread, parent_id)? else {
        return Ok(None);
    };
    let mut cohort = parent["delegatedCompletion"].clone();
    if cohort.is_null() {
        cohort = json!({"disposition":"open","nextGeneration":1,"delivery":null});
    }
    let mut candidates = parent_tasks(conn, thread, parent_id)?;
    candidates.retain(|task| state(task) == "pending" && terminal(task));
    if candidates.is_empty() {
        return Ok(None);
    }
    if !thread_record["archivedAt"].is_null() || cohort["disposition"] != "open" {
        let mut sequence = 0;
        for mut task in candidates {
            sequence = mark(conn, &mut task, "disposed", Value::Null, now, command)?;
        }
        return Ok(Some(sequence));
    }
    if thread_record["rs3QueueHeld"] == true {
        return Ok(None);
    }
    candidates.retain(|task| task["completionWake"] == "always" || terminal(&parent));
    if candidates.is_empty() {
        return Ok(None);
    }
    let mut delivery = cohort["delivery"].clone();
    let mut queued = None;
    if let Some(message_id) = delivery["messageId"].as_str() {
        if let Some(message) = message(conn, thread, message_id)? {
            if let Some(host) = message["runId"]
                .as_str()
                .map(|id| run(conn, thread, id))
                .transpose()?
                .flatten()
            {
                if host["status"] == "queued" {
                    queued = Some(message);
                } else if !terminal(&host) {
                    return Ok(None);
                } else {
                    delivery = Value::Null;
                }
            }
        }
    }
    let mut ids = list(&delivery, "taskIds").to_vec();
    for item in &mut candidates {
        if !ids.contains(&item["id"]) {
            item["rs3DeliveryAttempts"] = json!(item["rs3DeliveryAttempts"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1));
            ids.push(item["id"].clone());
        }
        mark(conn, item, "claimed", Value::Null, now, command)?;
    }
    if delivery.is_null() {
        let generation = cohort["nextGeneration"].as_u64().unwrap_or(1);
        delivery = json!({"generation":generation,"messageId":format!("message:rs3:completion:{}",uuid::Uuid::new_v4()),
            "taskIds":ids});
        cohort["nextGeneration"] = json!(generation + 1);
    }
    delivery["taskIds"] = json!(ids);
    cohort["delivery"] = delivery.clone();
    write_cohort(conn, &mut parent, cohort, now, command)?;
    let sequence = if let Some(mut message) = queued {
        edit_delivery(conn, thread, &mut message, &ids, now, command)?
    } else {
        let input = json!({"text":delivery_text(conn,thread,&ids)?,"creationSource":"server","createdBy":"system",
            "attachments":[],"delegatedCompletion":{"parentRunId":parent_id,"generation":delivery["generation"],"taskIds":ids}});
        Database::insert_user_turn(
            conn,
            &thread_record,
            thread,
            required(&delivery, "messageId")?,
            &input,
            command,
            "queued",
            now,
        )?
        .0
    };
    Ok(Some(sequence))
}

pub(crate) fn resolve(
    conn: &Connection,
    thread: &str,
    id: &str,
    kind: &str,
    observer: Value,
    now: &str,
    command: &str,
) -> Result<i64, String> {
    let mut task = task(conn, thread, id)?
        .filter(|task| task["origin"] == "app_owned")
        .ok_or("Delegated task was not found")?;
    if let Some(observer) = observer.as_str() {
        if run(conn, thread, observer)?.is_none() {
            return Err("Observing run does not belong to the parent thread".into());
        }
    }
    let parent_id = required(&task, "runId")?.to_owned();
    if kind == "acknowledged" && observer.is_null() {
        if !terminal(&task) || state(&task) != "pending" {
            return crate::orchestration_commands::sequence(conn).map_err(sql);
        }
        if let Some(parent) = run(conn, thread, &parent_id)? {
            if !terminal(&parent) {
                return crate::orchestration_commands::sequence(conn).map_err(sql);
            }
        }
        sweep(conn, thread, &parent_id, now, command)?;
        return crate::orchestration_commands::sequence(conn).map_err(sql);
    }
    if state(&task) == kind || (kind == "acknowledged" && state(&task) == "disposed") {
        return crate::orchestration_commands::sequence(conn).map_err(sql);
    }
    let observer = if kind == "acknowledged" {
        observer
    } else {
        Value::Null
    };
    let sequence = mark(conn, &mut task, kind, observer, now, command)?;
    let Some(mut parent) = run(conn, thread, &parent_id)? else {
        return Ok(sequence);
    };
    let mut cohort = parent["delegatedCompletion"].clone();
    let mut ids = list(&cohort["delivery"], "taskIds").to_vec();
    if !ids.iter().any(|candidate| candidate == id) {
        return Ok(sequence);
    }
    ids.retain(|candidate| candidate != id);
    let mut message = if let Some(message_id) = cohort["delivery"]["messageId"].as_str() {
        message(conn, thread, message_id)?
    } else {
        None
    };
    let host = message
        .as_ref()
        .and_then(|message| message["runId"].as_str())
        .map(|id| run(conn, thread, id))
        .transpose()?
        .flatten();
    if host.as_ref().is_none_or(|host| host["status"] == "queued") {
        if ids.is_empty() {
            if let Some(host) = host {
                let host = crate::orchestration_runs::cancel_queued(conn, &host, now, command)?;
                Database::append_thread_event(conn, thread, "run.updated", command, now, &host)
                    .map_err(sql)?;
            }
            cohort["delivery"] = Value::Null;
        } else if let Some(message) = message.as_mut() {
            edit_delivery(conn, thread, message, &ids, now, command)?;
        }
    }
    if !cohort["delivery"].is_null() {
        cohort["delivery"]["taskIds"] = json!(ids);
    }
    write_cohort(conn, &mut parent, cohort, now, command)
}

pub(crate) fn notification(message: &Value) -> Value {
    if message["notification"].is_object() {
        return message["notification"].clone();
    }
    let ids = list(&message["delegatedCompletion"], "taskIds");
    if ids.is_empty() {
        return Value::Null;
    }
    json!({"source":{"kind":"delegated_task","taskIds":ids},
        "outcome":"completed","summary":"Delegated task results","detail":message["text"]})
}

pub(crate) fn finish_card(
    conn: &Connection,
    thread: &str,
    message_id: &str,
    status: &str,
    now: &str,
    command: &str,
) -> Result<Option<i64>, String> {
    let Some(mut item) = read(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
          WHERE thread_id=?1 AND turn_item_id=?2 AND type='notification' AND status='pending'",
        params![thread, format!("turn-item:message:{message_id}")],
    )?
    else {
        return Ok(None);
    };
    item["status"] = json!(status);
    item["completedAt"] = json!(now);
    item["updatedAt"] = json!(now);
    conn.execute(
        "UPDATE orchestration_v2_projection_turn_items SET status=?3,updated_at=?4,payload_json=?5
         WHERE thread_id=?1 AND turn_item_id=?2",
        params![thread, item["id"].as_str(), status, now, item.to_string()],
    )
    .map_err(sql)?;
    Ok(Some(
        Database::append_thread_event(conn, thread, "turn-item.updated", command, now, &item)
            .map_err(sql)?,
    ))
}

pub(crate) fn end_delivery(
    conn: &Connection,
    thread: &str,
    message_id: &str,
    outcome: &str,
    now: &str,
    command: &str,
) -> Result<Option<i64>, String> {
    let Some(message) = message(conn, thread, message_id)? else {
        return Ok(None);
    };
    let ownership = &message["delegatedCompletion"];
    let Some(parent_id) = ownership["parentRunId"].as_str() else {
        return Ok(None);
    };
    let Some(mut parent) = run(conn, thread, parent_id)? else {
        return Ok(None);
    };
    let mut cohort = parent["delegatedCompletion"].clone();
    if cohort["disposition"] != "open" {
        return Ok(None);
    }
    let delivery = &cohort["delivery"];
    if delivery["messageId"] != message_id || delivery["generation"] != ownership["generation"] {
        return Ok(None);
    }
    for id in list(delivery, "taskIds").iter().filter_map(Value::as_str) {
        if let Some(mut task) = task(conn, thread, id)?.filter(|task| state(task) == "claimed") {
            mark(conn, &mut task, outcome, Value::Null, now, command)?;
            if outcome == "pending" && task["rs3DeliveryAttempts"].as_u64().unwrap_or_default() >= 2
            {
                crate::orchestration_runs::set_hold(conn, thread, true).map_err(sql)?;
            }
        }
    }
    cohort["delivery"] = Value::Null;
    let sequence = write_cohort(conn, &mut parent, cohort, now, command)?;
    Ok(Some(sequence))
}

pub(crate) fn accept(
    conn: &Connection,
    thread: &str,
    message_id: &str,
    now: &str,
    command: &str,
) -> Result<Option<i64>, String> {
    let Some(message) = message(conn, thread, message_id)? else {
        return Ok(None);
    };
    if let Some(host) = message["runId"]
        .as_str()
        .map(|id| run(conn, thread, id))
        .transpose()?
        .flatten()
    {
        if host["status"] == "queued" {
            return Ok(None);
        }
        if terminal(&host) {
            let unread_after_end: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items
                      WHERE thread_id=?1 AND turn_item_id=?2 AND type='notification'
                        AND status IN ('pending','cancelled'))",
                    params![thread, format!("turn-item:message:{message_id}")],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if unread_after_end {
                return Ok(None);
            }
        }
    }
    let card = finish_card(conn, thread, message_id, "completed", now, command)?;
    Ok(end_delivery(conn, thread, message_id, "delivered", now, command)?.or(card))
}

pub(crate) fn recover_pending(conn: &Connection) -> Result<Vec<(String, String)>, String> {
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT s.thread_id,s.run_id FROM orchestration_v2_projection_subagents s
           JOIN orchestration_v2_projection_threads t ON t.thread_id=s.thread_id
         WHERE s.origin='app_owned' AND s.run_id IS NOT NULL AND t.deleted_at IS NULL
           AND json_extract(s.payload_json,'$.completionDelivery.state')='pending'",
        )
        .map_err(sql)?;
    let result = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_delivery_combines_siblings_and_cancels_when_empty() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, parent) = db
            .add_user_message("t", "m", &json!({"text":"Start"}), "start", "running", now)
            .unwrap();
        let conn = db.conn.lock().unwrap();
        let root = run(&conn, "t", &parent).unwrap().unwrap()["rootNodeId"].clone();
        for id in ["one", "two"] {
            crate::orchestration_delegation::write_task(&conn,&json!({
                "id":id,"threadId":"t","runId":parent,"parentNodeId":root,"driver":"codex",
                "providerInstanceId":"codex","origin":"app_owned","status":"completed",
                "completionWake":"always","result":id,"completionDelivery":{"state":"pending","observedByRunId":null}
            }),"",now).unwrap();
            assert!(sweep(&conn, "t", &parent, now, "").unwrap().is_some());
        }
        let row = run(&conn, "t", &parent).unwrap().unwrap();
        let delivery = &row["delegatedCompletion"]["delivery"];
        assert_eq!(delivery["generation"], 1);
        assert_eq!(delivery["taskIds"], json!(["one", "two"]));
        let id = delivery["messageId"].as_str().unwrap();
        let wake = message(&conn, "t", id).unwrap().unwrap();
        let card = format!("turn-item:message:{id}");
        let read_card = || {
            read(&conn,"SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&card]).unwrap().unwrap()
        };
        assert_eq!(read_card()["type"], "notification");
        assert_eq!(read_card()["status"], "pending");
        assert_eq!(read_card()["source"]["taskIds"], json!(["one", "two"]));
        assert!(accept(&conn, "t", id, now, "").unwrap().is_none());
        resolve(&conn, "t", "one", "acknowledged", json!(parent), now, "").unwrap();
        assert_eq!(
            message(&conn, "t", id).unwrap().unwrap()["delegatedCompletion"]["taskIds"],
            json!(["two"])
        );
        resolve(&conn, "t", "two", "disposed", Value::Null, now, "").unwrap();
        assert_eq!(read_card()["status"], "cancelled");
        assert!(
            run(&conn, "t", &parent).unwrap().unwrap()["delegatedCompletion"]["delivery"].is_null()
        );
        assert_eq!(
            run(&conn, "t", wake["runId"].as_str().unwrap())
                .unwrap()
                .unwrap()["status"],
            "cancelled"
        );
    }

    #[test]
    fn unobserved_ack_waits_for_live_parent_and_dispose_clears_observer() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, parent) = db
            .add_user_message("t", "m", &json!({"text":"Start"}), "start", "running", now)
            .unwrap();
        let conn = db.conn.lock().unwrap();
        let root = run(&conn, "t", &parent).unwrap().unwrap()["rootNodeId"].clone();
        crate::orchestration_delegation::write_task(
            &conn,
            &json!({
                "id":"child1","threadId":"t","runId":parent,"parentNodeId":root,"driver":"codex",
                "providerInstanceId":"codex","origin":"app_owned","status":"completed",
                "completionWake":"always","result":"done",
                "completionDelivery":{"state":"pending","observedByRunId":null}
            }),
            "",
            now,
        )
        .unwrap();
        // Unobserved ack must not sweep while parent run is still live.
        resolve(&conn, "t", "child1", "acknowledged", Value::Null, now, "").unwrap();
        assert_eq!(
            state(&task(&conn, "t", "child1").unwrap().unwrap()),
            "pending"
        );
        // Dispose clears observedByRunId even when one is passed.
        resolve(&conn, "t", "child1", "disposed", json!(parent), now, "").unwrap();
        let disposed = task(&conn, "t", "child1").unwrap().unwrap();
        assert_eq!(state(&disposed), "disposed");
        assert!(disposed["completionDelivery"]["observedByRunId"].is_null());
    }

    #[test]
    fn late_accept_after_completed_run_with_pending_card_is_ignored() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, parent) = db
            .add_user_message("t", "m", &json!({"text":"Start"}), "start", "running", now)
            .unwrap();
        let conn = db.conn.lock().unwrap();
        let root = run(&conn, "t", &parent).unwrap().unwrap()["rootNodeId"].clone();
        crate::orchestration_delegation::write_task(
            &conn,
            &json!({
                "id":"child1","threadId":"t","runId":parent,"parentNodeId":root,"driver":"codex",
                "providerInstanceId":"codex","origin":"app_owned","status":"completed",
                "completionWake":"always","result":"done",
                "completionDelivery":{"state":"pending","observedByRunId":null}
            }),
            "",
            now,
        )
        .unwrap();
        assert!(sweep(&conn, "t", &parent, now, "").unwrap().is_some());
        let delivery =
            run(&conn, "t", &parent).unwrap().unwrap()["delegatedCompletion"]["delivery"].clone();
        let msg_id = delivery["messageId"].as_str().unwrap();
        let wake_run_id = message(&conn, "t", msg_id).unwrap().unwrap()["runId"]
            .as_str()
            .unwrap()
            .to_owned();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='completed', payload_json=json_set(payload_json,'$.status','completed') WHERE run_id=?1",
            [&wake_run_id],
        )
        .unwrap();
        // Host run completed while notification card is still pending -> unreadAfterEnd.
        assert!(accept(&conn, "t", msg_id, now, "").unwrap().is_none());
        assert_eq!(
            state(&task(&conn, "t", "child1").unwrap().unwrap()),
            "claimed"
        );
    }

    #[test]
    fn end_delivery_skips_closed_cohort_and_accept_checks_unread_only() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, parent) = db
            .add_user_message("t", "m", &json!({"text":"Start"}), "start", "running", now)
            .unwrap();
        let conn = db.conn.lock().unwrap();
        let root = run(&conn, "t", &parent).unwrap().unwrap()["rootNodeId"].clone();
        crate::orchestration_delegation::write_task(
            &conn,
            &json!({
                "id":"child1","threadId":"t","runId":parent,"parentNodeId":root,"driver":"codex",
                "providerInstanceId":"codex","origin":"app_owned","status":"completed",
                "completionWake":"always","result":"done",
                "completionDelivery":{"state":"pending","observedByRunId":null}
            }),
            "",
            now,
        )
        .unwrap();
        assert!(sweep(&conn, "t", &parent, now, "").unwrap().is_some());
        let delivery =
            run(&conn, "t", &parent).unwrap().unwrap()["delegatedCompletion"]["delivery"].clone();
        let msg_id = delivery["messageId"].as_str().unwrap();
        let wake_run_id = message(&conn, "t", msg_id).unwrap().unwrap()["runId"]
            .as_str()
            .unwrap()
            .to_owned();
        // Close the cohort disposition: end_delivery must leave the claimed task alone.
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.delegatedCompletion.disposition','closed') WHERE run_id=?1",
            [&parent],
        )
        .unwrap();
        assert!(end_delivery(&conn, "t", msg_id, "delivered", now, "")
            .unwrap()
            .is_none());
        assert_eq!(
            state(&task(&conn, "t", "child1").unwrap().unwrap()),
            "claimed"
        );
        // Re-open the cohort, mark host run failed with card already completed: accept should deliver.
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.delegatedCompletion.disposition','open') WHERE run_id=?1",
            [&parent],
        )
        .unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='failed', payload_json=json_set(payload_json,'$.status','failed') WHERE run_id=?1",
            [&wake_run_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status='completed', payload_json=json_set(payload_json,'$.status','completed') WHERE turn_item_id=?1",
            [format!("turn-item:message:{msg_id}")],
        )
        .unwrap();
        assert!(accept(&conn, "t", msg_id, now, "").unwrap().is_some());
        assert_eq!(
            state(&task(&conn, "t", "child1").unwrap().unwrap()),
            "delivered"
        );
    }
}
