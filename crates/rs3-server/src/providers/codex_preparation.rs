use crate::codex_projection::{item_base, root_node, terminalize};
use crate::codex_store::{field, persist, records, write, Record};
use crate::db::Database;
use rusqlite::Connection;
use serde_json::{json, Value};

const TITLE: &str = "Preparing workspace";

pub(super) fn preparing(db: &Database, thread: &str) -> Result<Option<Value>, String> {
    records(db, thread, "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND provider='codex' AND status='preparing' ORDER BY ordinal LIMIT 1")
        .map(|mut runs| runs.pop())
}

pub(crate) fn start_projection(
    conn: &Connection,
    run: &Value,
    now: &str,
    command_id: &str,
    sequence: &mut i64,
) -> rusqlite::Result<()> {
    let mut item = preparation_item(conn, run, now);
    persist(
        conn,
        field(run, "threadId"),
        Record::Item,
        &mut item,
        now,
        command_id,
        sequence,
    )
}

fn preparation_item(conn: &Connection, run: &Value, now: &str) -> Value {
    let id = crate::orchestration_prepare::preparation_item_id(conn, run);
    let mut item = item_base(run, &id, &run["rootNodeId"], "", now);
    item["type"] = json!("command_execution");
    item["title"] = json!(TITLE);
    item["input"] = json!(TITLE);
    item
}

pub(super) fn transition(
    db: &Database,
    thread: &str,
    cmd: &Value,
    run_id: &str,
) -> Result<i64, String> {
    let mut run = records(db, thread, "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND provider='codex'")?
        .into_iter().find(|run| run["id"] == run_id)
        .ok_or("Codex run is missing")?;
    let kind = field(cmd, "type");
    let retry = kind == "prepared-run.retry";
    if retry {
        if preparing(db, thread)?.is_some()
            || !matches!(field(&run, "status"), "failed" | "interrupted")
            || run["workspacePreparation"].is_null()
            || !run["startedAt"].is_null()
        {
            return Err("Codex run cannot retry workspace preparation".into());
        }
    } else if run["status"] != "preparing" {
        return Err("Codex run is not waiting for workspace preparation".into());
    }
    write(db, thread, Some(cmd), |conn, now, sequence| {
        let mut item = preparation_item(conn, &run, field(&run, "requestedAt"));
        item["updatedAt"] = json!(now);
        let mut root = root_node(&run);
        root["status"] = json!("pending");

        match kind {
            "prepared-run.progress" => {
                item["title"] = json!(if cmd["phase"] == "setup" {
                    "Starting setup script"
                } else {
                    "Preparing worktree"
                });
            }
            "prepared-run.release" => {
                terminalize(&mut item, "completed", now);
                item["title"] = json!("Workspace ready");
                item["exitCode"] = json!(0);
                run["status"] = json!("queued");
                run["queueHeld"] = json!(false);
            }
            "prepared-run.retry" => {
                run["status"] = json!("preparing");
                run["completedAt"] = Value::Null;
                root["completedAt"] = Value::Null;
                item["startedAt"] = json!(now);
            }
            _ => {
                let status = if kind == "prepared-run.fail" {
                    "failed"
                } else {
                    "interrupted"
                };
                terminalize(&mut run, status, now);
                terminalize(&mut root, status, now);
                terminalize(&mut item, status, now);
                item["title"] = json!(if status == "failed" {
                    "Workspace preparation failed"
                } else {
                    "Workspace preparation interrupted"
                });
                if let Some(message) = cmd["failure"]["message"].as_str() {
                    item["output"] = json!(message);
                }
            }
        }

        let command = field(cmd, "commandId");
        persist(
            conn,
            thread,
            Record::Item,
            &mut item,
            now,
            command,
            sequence,
        )?;
        if kind != "prepared-run.progress" {
            persist(conn, thread, Record::Run, &mut run, now, command, sequence)?;
            persist(
                conn,
                thread,
                Record::Node,
                &mut root,
                now,
                command,
                sequence,
            )?;
        }
        Ok(())
    })
}
