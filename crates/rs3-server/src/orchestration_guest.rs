use crate::db::Database;
use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub(crate) fn attribute(state: &AppState, input: &mut Value) -> Result<(), String> {
    if input["type"] != "message.dispatch" {
        return Ok(());
    }
    if let Some(context) = input["context"].as_object_mut() {
        context.remove("guest");
    }
    let Some(guest_id) = input["guestMessageId"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let id = required(input, "threadId")?;
    let command = required(input, "commandId")?;
    if crate::orchestration_commands::lookup_receipt(
        &state.db.conn.lock().unwrap(),
        command,
        "message.dispatch",
        id,
    )?
    .is_some()
    {
        return Ok(());
    }
    let thread = state.db.thread_payload(id).ok_or("Thread not found")?;
    let share = &thread["guestShare"];
    let message = list(share, "messages")
        .iter()
        .find(|msg| msg["id"] == guest_id && msg["status"] == "pending")
        .ok_or("Guest message is no longer pending")?;
    let name = share["guestName"].as_str().unwrap_or("Guest");
    let text = message["text"].as_str().unwrap_or_default();
    input["text"] = json!(format!(
        "Message from guest {name}, sent by the owner:\n\n{text}"
    ));
    if !input["context"].is_object() {
        input["context"] = json!({});
    }
    input["context"]["guest"] =
        json!({"guestMessageId":guest_id,"name":name,"text":text,"shareId":share["id"]});
    Ok(())
}

pub(crate) fn transition(
    conn: &Connection,
    thread: &str,
    guest: &Value,
    send: bool,
    time: &str,
    command: &str,
) -> Result<(), String> {
    if guest.is_null() {
        return Ok(());
    }
    let raw:Option<String>=conn.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [thread],|row|row.get(0)
    ).optional().map_err(|error| error.to_string())?;
    let Some(raw) = raw else {
        return Err("Thread not found".into());
    };
    let mut row: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let share = &mut row["guestShare"];
    let current = if send { "pending" } else { "sent" };
    let message = if !share.is_null() && share["id"] == guest["shareId"] {
        share["messages"].as_array_mut().and_then(|messages| {
            messages.iter_mut().find(|message| {
                message["id"] == guest["guestMessageId"] && message["status"] == current
            })
        })
    } else {
        None
    };
    let Some(message) = message else {
        return if send {
            Err("Guest message is no longer pending".into())
        } else {
            Ok(())
        };
    };
    message["status"] = json!(if send { "sent" } else { "dismissed" });
    if !send {
        message.as_object_mut().unwrap().remove("attachments");
    }
    row["updatedAt"] = json!(time);
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET updated_at=?2,payload_json=?3 WHERE thread_id=?1",
        params![thread,time,row.to_string()]).map_err(|error|error.to_string())?;
    Database::append_thread_event(
        conn,
        thread,
        "thread.guest-share-updated",
        command,
        time,
        &row,
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}
