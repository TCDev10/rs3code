use crate::db::Database;
use crate::orchestration::required;
use crate::state::AppState;
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::sync::Arc;

const OWNED_RUN: &str = "json_type(r.payload_json,'$.rs3WorkspaceStrategy') IS NOT NULL";

fn recover(db: &Database, time: &str) -> Result<Vec<(String, String)>, String> {
    let sql = |error: rusqlite::Error| error.to_string();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let interrupted = {
        let mut rows = tx.prepare(&format!("SELECT payload_json FROM orchestration_v2_projection_runs r
          WHERE {OWNED_RUN} AND status IN ('starting','running','waiting') ORDER BY thread_id,ordinal")).map_err(sql)?;
        let rows = rows
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql)?
    };
    let mut recovered = Vec::new();
    for raw in interrupted {
        let mut record: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let (thread, run) = (
            required(&record, "threadId")?.to_owned(),
            required(&record, "id")?.to_owned(),
        );
        let waiting: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
              WHERE thread_id=?1 AND status='pending')",
                [&thread],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if waiting {
            crate::orchestration_runs::set_hold(&tx, &thread, true).map_err(sql)?;
        }
        crate::orchestration_runs::update_run(&tx, &record, "interrupted", time).map_err(sql)?;
        tx.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status='interrupted',updated_at=?2,
             payload_json=json_set(payload_json,'$.status','interrupted','$.updatedAt',?2,'$.completedAt',?2)
              WHERE run_id=?1 AND status IN ('pending','running','waiting')",params![run,time]
        ).map_err(sql)?;
        record["status"] = json!("interrupted");
        record["completedAt"] = json!(time);
        record["queuePosition"] = Value::Null;
        Database::append_thread_event(&tx, &thread, "run.updated", "", time, &record)
            .map_err(sql)?;
        recovered.push((thread, run));
    }
    tx.commit().map_err(sql)?;
    Ok(recovered)
}

fn preparing(conn: &Connection) -> Result<Vec<(String, String, String)>, rusqlite::Error> {
    let mut rows = conn.prepare(&format!(
        "SELECT r.thread_id, r.run_id, COALESCE(json_extract(r.payload_json,'$.rs3PreparationAttempt'),r.run_id)
        FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_threads t ON r.thread_id=t.thread_id
        WHERE {OWNED_RUN} AND r.status='preparing' AND t.archived_at IS NULL AND t.deleted_at IS NULL
          AND json_type(r.payload_json,'$.rs3WorkspaceStrategy')='object'
          AND json_extract(t.payload_json,'$.rs3QueueHeld') IS NOT 1
        ORDER BY r.requested_at"
    ))?;
    let result = rows
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect();
    result
}

fn eligible(conn: &Connection, time: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut rows = conn.prepare(&format!(
        "SELECT DISTINCT r.thread_id FROM orchestration_v2_projection_runs r
          JOIN orchestration_v2_projection_threads t ON r.thread_id=t.thread_id
         WHERE {OWNED_RUN} AND r.status='queued' AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND json_extract(t.payload_json,'$.rs3QueueHeld') IS NOT 1
           AND json_extract(t.payload_json,'$.settledOverride') IS NOT 'settled'
           AND COALESCE(julianday(json_extract(t.payload_json,'$.snoozedUntil'))<=julianday(?1),1)
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs active
                          WHERE active.thread_id=r.thread_id AND active.status IN ('preparing','starting','running','waiting'))
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests active
                          WHERE active.thread_id=r.thread_id AND active.status='pending')
         ORDER BY r.requested_at"
    ))?;
    let result = rows.query_map([time], |row| row.get(0))?.collect();
    result
}

pub(crate) fn start(state: &Arc<AppState>) {
    if let Ok(interrupted) = recover(&state.db, &crate::threads::now()) {
        for (thread, run) in interrupted {
            crate::orchestration_runtime::session_ended(state, &thread, &run);
            crate::orchestration_delegation::finished(
                state,
                &thread,
                "interrupted",
                None,
                &crate::threads::now(),
            );
        }
    }
    let pending = preparing(&state.db.conn.lock().unwrap()).unwrap_or_default();
    for (thread, run, ticket) in pending {
        crate::orchestration_prepare::start(state, &thread, &run, &ticket);
    }
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            let _ = tokio::task::spawn_blocking(move || {
                crate::orchestration_delegation::reconcile_pending(&state, None);
                let ready = eligible(&state.db.conn.lock().unwrap(), &crate::threads::now())
                    .unwrap_or_default();
                let _ = crate::orchestration_attachments::drain_cleanup(&state);
                for thread in ready {
                    let _ = crate::orchestration_runs::activate_queued(&state, &thread);
                }
            })
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_interrupts_launched_work_and_preserves_a_held_queue() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, running) = db
            .add_user_message("t", "m1", &json!({"text":"First"}), "first", "running", now)
            .unwrap();
        let (_, queued) = db
            .add_user_message(
                "t",
                "m2",
                &json!({"text":"Second"}),
                "second",
                "queued",
                now,
            )
            .unwrap();
        assert_eq!(recover(&db, now).unwrap(), vec![("t".to_owned(), running)]);
        assert!(recover(&db, now).unwrap().is_empty());
        assert_eq!(eligible(&db.conn.lock().unwrap(), now).unwrap(), vec!["t"]);
        crate::orchestration_runs::set_hold(&db.conn.lock().unwrap(), "t", true).unwrap();
        assert!(eligible(&db.conn.lock().unwrap(), now).unwrap().is_empty());
        let projection = db.thread_projection("t").unwrap();
        assert_eq!(projection["runs"][0]["status"], "interrupted");
        assert_eq!(projection["runs"][1]["id"], queued);
        assert_eq!(projection["runs"][1]["status"], "queued");
    }
}
