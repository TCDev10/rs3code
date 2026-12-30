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
const COMMAND_TAIL: usize = 64 * 1024;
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

struct LiveCommandTail {
    text: String,
    finished: bool,
}

fn live_command_tails() -> &'static std::sync::Mutex<HashMap<(String, String), LiveCommandTail>> {
    static TAILS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<(String, String), LiveCommandTail>>,
    > = std::sync::OnceLock::new();
    TAILS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn remember_live_command(thread: &str, item_id: &str, output: Option<&str>, complete: bool) {
    let mut tails = live_command_tails().lock().unwrap();
    let key = (thread.to_owned(), item_id.to_owned());
    if let Some(output) = output {
        let entry = tails.entry(key.clone()).or_insert(LiveCommandTail {
            text: String::new(),
            finished: false,
        });
        entry.text = output.to_owned();
        keep_command_tail(&mut entry.text);
    }
    if complete {
        if let Some(entry) = tails.get_mut(&key) {
            entry.finished = true;
        }
    }
}

fn live_command_output(thread: &str, item_id: &str) -> Option<String> {
    live_command_tails()
        .lock()
        .unwrap()
        .get(&(thread.to_owned(), item_id.to_owned()))
        .map(|tail| tail.text.clone())
}

fn persisted_source(raw: &str) -> (String, bool) {
    let total = raw.encode_utf16().count();
    if total <= MAX_COMMAND_SOURCE {
        return (raw.to_owned(), false);
    }
    let mut units = 0;
    let mut start = 0;
    let skip = total - MAX_COMMAND_SOURCE;
    for (byte, ch) in raw.char_indices() {
        if units >= skip {
            start = byte;
            break;
        }
        units += ch.len_utf16();
        start = byte + ch.len_utf8();
    }
    let mut source = raw[start..].to_owned();
    if let Some(newline) = source.find('\n') {
        let rest = source[newline + 1..].encode_utf16().count();
        if rest >= 64 * 1024 {
            source = source[newline + 1..].to_owned();
        }
    }
    (source, true)
}

pub(crate) fn output_frame(item: &Value, previous: Option<&Value>) -> Value {
    let raw_full = item["output"].as_str().unwrap_or_default();
    let (raw_owned, source_cut) = persisted_source(raw_full);
    let raw = raw_owned.as_str();
    let (output, normalized) = crate::orchestration_terminal::normalize(raw);
    let normalized = normalized || source_cut;
    let running = matches!(
        item["status"].as_str(),
        Some("pending" | "running" | "waiting")
    );
    let tail = output.as_str();
    if running {
        if let Some(previous_raw) = previous.and_then(|previous| previous["output"].as_str()) {
            if let Some(append) = (!previous_raw.is_empty())
                .then(|| raw_full.strip_prefix(previous_raw))
                .flatten()
                .filter(|text| text.encode_utf16().count() <= 16 * 1024)
            {
                return json!({"kind":"append", "text":append, "truncated":normalized, "running":true});
            }
        }
    }
    json!({"kind":"replace", "text":tail, "truncated":normalized, "running":running})
}

pub(crate) fn output(state: &AppState, input: &Value) -> Result<Value, String> {
    let thread = required(input, "threadId")?;
    let item = required(input, "itemId")?;
    let mut stored = state
        .db
        .turn_item(thread, item)?
        .filter(|item| item["type"] == "command_execution")
        .ok_or_else(|| "No such command.".to_owned())?;
    let running = matches!(
        stored["status"].as_str(),
        Some("pending" | "running" | "waiting")
    );
    if let Some(live) = live_command_output(thread, item) {
        if running || stored.get("output").is_none() || stored["output"].is_null() {
            stored["output"] = json!(live);
        }
    }
    Ok(stored)
}

pub(crate) fn record_command(
    state: &AppState,
    thread: &str,
    run: &str,
    item: &Value,
    complete: bool,
    driver: Option<&str>,
) -> Result<(), String> {
    let native = required(item, "id")?;
    let time = crate::threads::now();
    let item_id = match driver {
        Some(driver) => format!(
            "turn-item:provider:{}:native-item:{}",
            crate::threads::encode_uri_component(driver),
            crate::threads::encode_uri_component(native),
        ),
        None => format!("turn-item:rs3:{run}:{native}"),
    };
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
        remember_live_command(
            thread,
            &item_id,
            item["aggregated_output"].as_str(),
            complete,
        );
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
    let snapshot_only = payload["itemId"]
        .as_str()
        .is_some_and(|id| id.starts_with("turn-item:provider:"));
    let mut frame = crate::orchestration_work::output_frame(&item, None);
    if snapshot_only && frame["kind"] == "append" {
        frame = crate::orchestration_work::output_frame(&item, None);
    }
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
                let mut frame = crate::orchestration_work::output_frame(&item, Some(&previous));
                if snapshot_only && frame["kind"] == "append" {
                    frame = crate::orchestration_work::output_frame(&item, None);
                }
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
