use crate::orchestration::required;
use crate::rpc::{chunk, failure, success, Out, ReqId};
use crate::state::AppState;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

const SCRIPT_LIMIT: usize = 256 * 1024;
const COMMAND_TAIL: usize = 48_000;
pub(crate) const MAX_COMMAND_SOURCE: usize = 4 * COMMAND_TAIL;

pub(crate) fn keep_command_tail(output: &mut String) {
    let mut start = output.len().saturating_sub(MAX_COMMAND_SOURCE);
    while !output.is_char_boundary(start) {
        start += 1;
    }
    output.drain(..start);
}

pub(crate) fn script(input: &Value) -> Result<Value, Value> {
    let path = input["scriptPath"].as_str().unwrap_or_default();
    let fail = |reason| json!({"_tag":"OrchestrationGetWorkflowScriptError", "reason":reason, "scriptPath":path});
    let path = Path::new(path);
    if !path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("js") {
        return Err(fail("invalid-path"));
    }
    let home = std::env::home_dir().ok_or_else(|| fail("root-unavailable"))?;
    let root = home.join(".claude").join("projects");
    read_script(&root, path).map_err(fail)
}

fn read_script(root: &Path, path: &Path) -> Result<Value, &'static str> {
    let root = root.canonicalize().map_err(|_| "root-unavailable")?;
    let resolved = path.canonicalize().map_err(|_| "not-found")?;
    if !resolved.starts_with(root) {
        return Err("outside-root");
    }
    if resolved.extension().and_then(|ext| ext.to_str()) != Some("js") {
        return Err("not-js");
    }
    if !resolved
        .symlink_metadata()
        .map_err(|_| "read-failed")?
        .is_file()
    {
        return Err("not-regular-file");
    }
    let input = std::fs::File::open(&resolved).map_err(|_| "read-failed")?;
    let opened = input.metadata().map_err(|_| "read-failed")?;
    let current = resolved
        .symlink_metadata()
        .map_err(|_| "changed-during-read")?;
    if !opened.is_file() || !current.is_file() {
        return Err("not-regular-file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.ino() != current.ino() || opened.dev() != current.dev() {
            return Err("changed-during-read");
        }
    }
    if resolved.canonicalize().ok().as_ref() != Some(&resolved) {
        return Err("changed-during-read");
    }
    let mut buffer = Vec::new();
    input
        .take(SCRIPT_LIMIT as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| "read-failed")?;
    let truncated = buffer.len() > SCRIPT_LIMIT;
    buffer.truncate(SCRIPT_LIMIT);
    if truncated {
        if let Err(error) = std::str::from_utf8(&buffer) {
            if error.error_len().is_none() {
                buffer.truncate(error.valid_up_to());
            }
        }
    }
    Ok(
        json!({"scriptPath":resolved, "contents":String::from_utf8_lossy(&buffer), "truncated":truncated}),
    )
}

pub(crate) fn output_frame(item: &Value, previous: Option<&Value>) -> Value {
    let raw = item["output"].as_str().unwrap_or_default();
    let (output, normalized) = crate::orchestration_terminal::normalize(raw);
    let running = matches!(
        item["status"].as_str(),
        Some("pending" | "running" | "waiting")
    );
    let mut start = output.len().saturating_sub(COMMAND_TAIL);
    while !output.is_char_boundary(start) {
        start += 1;
    }
    let tail = &output[start..];
    if start == 0 && running {
        if let Some((previous_text, _)) = previous
            .and_then(|previous| previous["output"].as_str())
            .map(crate::orchestration_terminal::normalize)
        {
            if let Some(append) = (!previous_text.is_empty())
                .then(|| tail.strip_prefix(&previous_text))
                .flatten()
                .filter(|text| text.len() <= 16 * 1024)
            {
                return json!({"kind":"append", "text":append, "truncated":false, "running":true});
            }
        }
    }
    json!({"kind":"replace", "text":tail, "truncated":normalized || start > 0, "running":running})
}

pub(crate) fn output(state: &AppState, input: &Value) -> Result<Value, String> {
    let thread = required(input, "threadId")?;
    let item = required(input, "itemId")?;
    state
        .db
        .turn_item(thread, item)?
        .filter(|item| item["type"] == "command_execution")
        .ok_or_else(|| "No such command.".to_owned())
}

pub(crate) fn record_command(
    state: &AppState,
    thread: &str,
    run: &str,
    item: &Value,
    complete: bool,
) -> Result<(), String> {
    let native = required(item, "id")?;
    let time = crate::threads::now();
    let item_id = format!("turn-item:rs3:{run}:{native}");
    let status = if !complete {
        "running"
    } else if item["status"] == "failed" {
        "failed"
    } else {
        "completed"
    };
    let seq = {
        let mut connection = state.db.conn.lock().unwrap();
        let db_error = |error: rusqlite::Error| error.to_string();
        let tx = connection.transaction().map_err(db_error)?;
        let node: Option<String> = tx.query_row(
            "SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs
             WHERE run_id=?1 AND thread_id=?2 AND status IN ('starting','running','waiting')",
            params![run,thread], |row| row.get(0),
        ).optional().map_err(db_error)?;
        let Some(node) = node else {
            return Ok(());
        };
        let existing: Option<(i64, String)> = tx.query_row(
            "SELECT ordinal, json_extract(payload_json,'$.startedAt') FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&item_id], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional().map_err(db_error)?;
        let (position, started) = existing.unwrap_or_else(|| {
            (
                crate::db::Database::next_turn_ordinal(&tx, thread),
                time.clone(),
            )
        });
        let mut row = json!({
            "id":item_id,"threadId":thread,"runId":run,"nodeId":node,
            "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
            "ordinal":position,"status":status,"title":null,"startedAt":started,
            "completedAt":complete.then_some(&time),"updatedAt":time,"type":"command_execution",
            "input":item["command"].as_str().unwrap_or_default(),
        });
        if let Some(text) = item["aggregated_output"].as_str() {
            let mut output = text.to_owned();
            keep_command_tail(&mut output);
            row["output"] = json!(output);
        }
        if let Some(code) = item["exit_code"].as_i64() {
            row["exitCode"] = json!(code);
        }
        tx.execute(
            "INSERT INTO orchestration_v2_projection_turn_items
              (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,'command_execution',?6,?7,?8)
             ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
            params![item_id,thread,run,node,position,status,time,row.to_string()],
        ).map_err(db_error)?;
        tx.execute(
            "INSERT OR IGNORE INTO orchestration_v2_turn_item_positions (thread_id,turn_item_id,ordinal) VALUES (?1,?2,?3)",
            params![thread,item_id,position],
        ).map_err(db_error)?;
        let seq = crate::db::Database::append_thread_event(
            &tx,
            thread,
            "turn-item.updated",
            "",
            &time,
            &row,
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        seq
    };
    crate::threads::publish_shell(state, thread, seq);
    crate::threads::publish_thread(state, thread);
    Ok(())
}

pub(crate) fn subscribe_command_output(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    payload: Value,
) {
    let mut updates = state.thread_changes.subscribe();
    let command_error = |message: String| {
        json!({
            "_tag":"OrchestrationV2CommandOutputError", "threadId":payload["threadId"], "message":message,
        })
    };
    let item = match crate::orchestration_work::output(state, &payload) {
        Ok(item) => item,
        Err(message) => {
            let _ = tx.send(failure(&id, command_error(message)));
            return;
        }
    };
    let frame = crate::orchestration_work::output_frame(&item, None);
    let running = frame["running"] == true;
    if tx.send(chunk(&id, vec![frame])).is_err() {
        return;
    }
    if !running {
        let _ = tx.send(success(&id, Value::Null));
        return;
    }
    let state = Arc::clone(state);
    let tx = tx.clone();
    let request = id.clone();
    let disconnected = command_error("Lost the thread's event stream.".into());
    streams.insert(
        id,
        tokio::spawn(async move {
            let mut previous = item;
            loop {
                match updates.recv().await {
                    Ok((thread, _)) if payload["threadId"] != thread => continue,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => {
                        let _ = tx.send(failure(&request, disconnected));
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                for _ in 0..256 {
                    if !matches!(
                        updates.try_recv(),
                        Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
                    ) {
                        break;
                    }
                }
                let Ok(item) = crate::orchestration_work::output(&state, &payload) else {
                    let _ = tx.send(failure(&request, disconnected));
                    break;
                };
                if item == previous {
                    continue;
                }
                let frame = crate::orchestration_work::output_frame(&item, Some(&previous));
                let running = frame["running"] == true;
                if tx.send(chunk(&request, vec![frame])).is_err() {
                    break;
                }
                if !running {
                    let _ = tx.send(success(&request, Value::Null));
                    break;
                }
                previous = item;
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_reads_are_contained_and_bounded() {
        let test = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("script-test-{}", uuid::Uuid::new_v4()));
        let root = test.join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("workflow.js");
        std::fs::write(&script, "a".repeat(SCRIPT_LIMIT - 1) + "\u{e9}").unwrap();
        let result = read_script(&root, &script).unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(result["contents"].as_str().unwrap().len(), SCRIPT_LIMIT - 1);
        let other = test.join("outside.js");
        std::fs::write(&other, "test").unwrap();
        assert_eq!(read_script(&root, &other), Err("outside-root"));
        std::fs::remove_dir_all(test).unwrap();
    }

    #[test]
    fn output_replaces_at_completion_and_appends_during_execution() {
        let previous = json!({"output":"one"});
        let current = json!({"output":"one two","status":"running"});
        assert_eq!(
            output_frame(&current, Some(&previous)),
            json!({"kind":"append","text":" two","truncated":false,"running":true})
        );
        let finished = json!({"output":"one two","status":"completed"});
        assert_eq!(
            output_frame(&finished, Some(&current)),
            json!({"kind":"replace","text":"one two","truncated":false,"running":false})
        );
    }
}
