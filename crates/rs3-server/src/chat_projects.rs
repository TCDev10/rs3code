//! Chat projects with system instructions and context files (Fase 5).

use crate::state::AppState;
use rusqlite::params;
use serde_json::{json, Value};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rs3_chat_projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    instructions TEXT NOT NULL DEFAULT '',
    context_files_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
";

fn ensure_schema(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(SCHEMA).map_err(|e| e.to_string())
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn row_to_value(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let files_raw: String = row.get(3)?;
    let files: Value = serde_json::from_str(&files_raw).unwrap_or_else(|_| json!([]));
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "name": row.get::<_, String>(1)?,
        "instructions": row.get::<_, String>(2)?,
        "contextFiles": files,
        "createdAt": row.get::<_, String>(4)?,
        "updatedAt": row.get::<_, String>(5)?,
    }))
}

pub fn list(state: &AppState) -> Result<Value, String> {
    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, name, instructions, context_files_json, created_at, updated_at
                 FROM rs3_chat_projects ORDER BY updated_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], row_to_value)
            .map_err(|e| e.to_string())?;
        let projects: Vec<Value> = rows.flatten().collect();
        Ok(json!({ "projects": projects }))
    })
}

pub fn create(state: &AppState, payload: &Value) -> Result<Value, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "name is required".to_string())?;
    let instructions = payload
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let files = payload
        .get("contextFiles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files_json = serde_json::to_string(&files).unwrap_or_else(|_| "[]".into());
    let id = format!("cproj:{}", uuid::Uuid::new_v4());
    let now = now_iso();
    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        conn.execute(
            "INSERT INTO rs3_chat_projects (id, name, instructions, context_files_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id, name, instructions, files_json, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({
            "project": {
                "id": id,
                "name": name,
                "instructions": instructions,
                "contextFiles": files,
                "createdAt": now,
                "updatedAt": now,
            }
        }))
    })
}

pub fn update(state: &AppState, payload: &Value) -> Result<Value, String> {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "id is required".to_string())?;
    let now = now_iso();
    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        let existing: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT name, instructions, context_files_json, created_at FROM rs3_chat_projects WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .ok();
        let Some((old_name, old_instr, old_files, created_at)) = existing else {
            return Err(format!("chat project {id} not found"));
        };
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&old_name);
        let instructions = payload
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or(&old_instr);
        let files_val = payload
            .get("contextFiles")
            .and_then(Value::as_array)
            .map(|a| Value::Array(a.clone()))
            .unwrap_or_else(|| serde_json::from_str(&old_files).unwrap_or_else(|_| json!([])));
        let files_json = serde_json::to_string(&files_val).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "UPDATE rs3_chat_projects SET name = ?2, instructions = ?3, context_files_json = ?4, updated_at = ?5 WHERE id = ?1",
            params![id, name, instructions, files_json, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({
            "project": {
                "id": id,
                "name": name,
                "instructions": instructions,
                "contextFiles": files_val,
                "createdAt": created_at,
                "updatedAt": now,
            }
        }))
    })
}

pub fn delete(state: &AppState, payload: &Value) -> Result<Value, String> {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "id is required".to_string())?;
    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        let deleted = conn
            .execute("DELETE FROM rs3_chat_projects WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(json!({ "deleted": deleted > 0 }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::test_state;

    #[test]
    fn chat_projects_crud_round_trip() {
        let (_home, state) = test_state();
        let created = create(
            &state,
            &json!({
                "name": "Product Strategy",
                "instructions": "Respond concisely in Italian.",
                "contextFiles": ["notes/roadmap.md"]
            }),
        )
        .unwrap();
        let id = created["project"]["id"].as_str().unwrap().to_owned();
        assert_eq!(list(&state).unwrap()["projects"].as_array().unwrap().len(), 1);
        let updated = update(
            &state,
            &json!({ "id": id, "instructions": "Respond in English with bullet points." }),
        )
        .unwrap();
        assert_eq!(
            updated["project"]["instructions"],
            "Respond in English with bullet points."
        );
        assert_eq!(delete(&state, &json!({ "id": id })).unwrap()["deleted"], true);
        assert_eq!(list(&state).unwrap()["projects"].as_array().unwrap().len(), 0);
    }
}
