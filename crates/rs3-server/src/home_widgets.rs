//! Home Screen widgets RPCs (T3 Code v0.1.17), sharing the server SQLite database.

use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use tokio::sync::watch;

pub struct HomeWidgets {
    changes: watch::Sender<u64>,
}

impl HomeWidgets {
    pub fn new() -> Self {
        let (changes, _) = watch::channel(0u64);
        Self { changes }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn notify(&self) {
        self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
    }
}

impl Default for HomeWidgets {
    fn default() -> Self {
        Self::new()
    }
}

fn ensure_table(conn: &Connection) -> Result<(), Value> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS home_widgets (
            widget_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            elements_json TEXT NOT NULL,
            thread_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )
    .map_err(|_| error("Could not initialize Home Screen widgets.", None))
}

fn error(message: impl Into<String>, id: Option<&str>) -> Value {
    let mut e = json!({ "_tag": "HomeWidgetError", "message": message.into() });
    if let Some(id) = id {
        e["widgetId"] = json!(id);
    }
    e
}

fn list_conn(conn: &Connection) -> Result<Value, Value> {
    ensure_table(conn)?;
    let read = |_| error("Could not read Home Screen widgets.", None);
    let mut stmt = conn
        .prepare(
            "SELECT widget_id, title, elements_json, thread_id, created_at, updated_at
             FROM home_widgets ORDER BY updated_at DESC",
        )
        .map_err(read)?;
    let rows = stmt
        .query_map([], |row| {
            let mut widget = json!({
                "id": row.get::<_, String>(0)?,
                "title": row.get::<_, String>(1)?,
                "createdAt": row.get::<_, String>(4)?,
                "updatedAt": row.get::<_, String>(5)?,
            });
            if let Some(thread) = row.get::<_, Option<String>>(3)? {
                widget["threadId"] = json!(thread);
            }
            Ok((widget, row.get::<_, String>(2)?))
        })
        .map_err(read)?;
    let mut widgets = Vec::new();
    for row in rows {
        let (mut w, elements) = row.map_err(read)?;
        w["elements"] = serde_json::from_str(&elements)
            .map_err(|_| error("Stored Home Screen widgets are unreadable.", None))?;
        widgets.push(w);
    }
    Ok(json!({ "widgets": widgets }))
}

fn apply_element_edits(elements: &mut [Value], input: &Value) -> usize {
    let mut applied = 0;
    for (index, element) in elements.iter_mut().enumerate() {
        if element["type"] == "counter" {
            if let Some(edit) = input["counters"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .find(|e| e["element"] == index && e["label"] == element["label"])
            {
                element["value"] = edit["value"].clone();
                applied += 1;
            }
        } else if element["type"] == "list" && element["toggleable"] == true {
            for (i, item) in element["items"]
                .as_array_mut()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if let Some(edit) = input["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                    .find(|e| e["element"] == index && e["item"] == i && e["text"] == item["text"])
                {
                    item["done"] = edit["done"].clone();
                    applied += 1;
                }
            }
        }
    }
    applied
}

fn delete_conn(conn: &Connection, id: &str) -> Result<Value, Value> {
    ensure_table(conn)?;
    let id = id.trim();
    if id.is_empty() {
        return Err(error("Widget id is required.", None));
    }
    let deleted = conn
        .execute("DELETE FROM home_widgets WHERE widget_id = ?1", [id])
        .map_err(|_| error("Could not delete the Home Screen widget.", Some(id)))?;
    if deleted == 0 {
        return Err(error(
            format!("No Home Screen widget has id {id}."),
            Some(id),
        ));
    }
    Ok(json!({ "id": id }))
}

fn validate_apply_edits(input: &Value) -> Result<(), String> {
    if input["id"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
    {
        return Err("Missing key\n  at [\"id\"]".into());
    }
    for field in ["items", "counters"] {
        let Some(edits) = input[field].as_array() else {
            return Err(format!("Expected an array\n  at [\"{field}\"]"));
        };
        for (i, edit) in edits.iter().enumerate() {
            let valid = edit["element"].is_i64()
                && if field == "items" {
                    edit["item"].is_i64() && edit["text"].is_string() && edit["done"].is_boolean()
                } else {
                    edit["label"].is_string() && edit["value"].is_i64()
                };
            if !valid {
                return Err(format!("Invalid widget edit\n  at [\"{field}\"][{i}]"));
            }
        }
    }
    Ok(())
}

fn apply_edits_conn(conn: &Connection, input: &Value, now_iso: &str) -> Result<Value, Value> {
    ensure_table(conn)?;
    let id = input["id"].as_str().map(str::trim).unwrap_or_default();
    if id.is_empty() {
        return Err(error("Widget id is required.", None));
    }
    let stored: Option<(String, String)> = conn
        .query_row(
            "SELECT elements_json, updated_at FROM home_widgets WHERE widget_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| error("Could not read Home Screen widget.", Some(id)))?;
    let Some((elements_json, _previous_updated_at)) = stored else {
        return Ok(json!({ "applied": 0 }));
    };
    let mut elements: Vec<Value> = serde_json::from_str(&elements_json)
        .map_err(|_| error("Stored Home Screen widgets are unreadable.", Some(id)))?;
    let applied = apply_element_edits(&mut elements, input);
    if applied == 0 {
        return Ok(json!({ "applied": 0 }));
    }
    let updated = serde_json::to_string(&elements)
        .map_err(|_| error("Could not save the widget's changes.", Some(id)))?;
    conn.execute(
        "UPDATE home_widgets SET elements_json = ?2, updated_at = ?3 WHERE widget_id = ?1",
        params![id, updated, now_iso],
    )
    .map_err(|_| error("Could not save the widget's changes.", Some(id)))?;
    Ok(json!({ "applied": applied, "updatedAt": now_iso }))
}

pub fn list(state: &AppState) -> Result<Value, Value> {
    let conn = state.db.conn.lock().unwrap();
    list_conn(&conn)
}

pub fn delete(state: &AppState, input: &Value) -> Result<Value, Value> {
    let id = input["id"].as_str().unwrap_or_default();
    let result = {
        let conn = state.db.conn.lock().unwrap();
        delete_conn(&conn, id)
    };
    if result.is_ok() {
        state.home_widgets.notify();
    }
    result
}

pub enum ApplyError {
    Defect(String),
    Failure(Value),
}

pub fn apply_edits(state: &AppState, input: &Value) -> Result<Value, ApplyError> {
    validate_apply_edits(input).map_err(ApplyError::Defect)?;
    let now = crate::threads::now();
    let result = {
        let conn = state.db.conn.lock().unwrap();
        apply_edits_conn(&conn, input, &now).map_err(ApplyError::Failure)?
    };
    if result["applied"].as_u64().unwrap_or(0) > 0 {
        state.home_widgets.notify();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_edit_and_delete_widgets_round_trip() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_table(&conn).unwrap();
        assert_eq!(list_conn(&conn).unwrap()["widgets"], json!([]));

        let elements = json!([
            { "type": "counter", "label": "Pomodoros", "value": 1 },
            { "type": "list", "toggleable": true, "items": [{ "text": "Ship", "done": false }] }
        ]);
        conn.execute(
            "INSERT INTO home_widgets (widget_id, title, elements_json, thread_id, created_at, updated_at)
             VALUES ('w1', 'Focus', ?1, 't1', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [elements.to_string()],
        )
        .unwrap();

        let edited = apply_edits_conn(
            &conn,
            &json!({
                "id": "w1",
                "counters": [{ "element": 0, "label": "Pomodoros", "value": 3 }],
                "items": [{ "element": 1, "item": 0, "text": "Ship", "done": true }]
            }),
            "2026-01-01T00:01:00.000Z",
        )
        .unwrap();
        assert_eq!(
            edited,
            json!({ "applied": 2, "updatedAt": "2026-01-01T00:01:00.000Z" })
        );

        assert!(validate_apply_edits(&json!({
            "id": "w1",
            "counters": [{ "element": 0, "label": "Pomodoros", "value": "bad" }],
            "items": []
        }))
        .is_err());
        assert_eq!(
            apply_edits_conn(
                &conn,
                &json!({ "id": "missing", "counters": [], "items": [] }),
                "2026-01-01T00:02:00.000Z"
            )
            .unwrap(),
            json!({ "applied": 0 })
        );

        let listed = list_conn(&conn).unwrap();
        assert_eq!(listed["widgets"][0]["elements"][0]["value"], 3);
        assert_eq!(
            listed["widgets"][0]["elements"][1]["items"][0]["done"],
            true
        );

        assert_eq!(delete_conn(&conn, "w1").unwrap(), json!({ "id": "w1" }));
        assert_eq!(
            delete_conn(&conn, "w1").unwrap_err()["_tag"],
            "HomeWidgetError"
        );
    }
}
