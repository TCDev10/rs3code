//! Cross-chat memory store (Fase 5): SQLite-backed CRUD scoped by profile or project.

use crate::state::AppState;
use rusqlite::params;
use serde_json::{json, Value};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rs3_memories (
    id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL DEFAULT 'profile',
    scope_id TEXT NOT NULL DEFAULT 'default',
    title TEXT NOT NULL,
    content TEXT NOT NULL,
    tags_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rs3_memories_scope ON rs3_memories(scope_kind, scope_id, updated_at DESC);
";

fn ensure_schema(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(SCHEMA).map_err(|e| e.to_string())
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn valid_scope_kind(raw: &str) -> Result<&str, String> {
    match raw {
        "profile" | "project" => Ok(raw),
        _ => Err("scopeKind must be 'profile' or 'project'".into()),
    }
}

fn row_to_value(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let tags_raw: String = row.get(5)?;
    let tags: Value = serde_json::from_str(&tags_raw).unwrap_or_else(|_| json!([]));
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "scopeKind": row.get::<_, String>(1)?,
        "scopeId": row.get::<_, String>(2)?,
        "title": row.get::<_, String>(3)?,
        "content": row.get::<_, String>(4)?,
        "tags": tags,
        "createdAt": row.get::<_, String>(6)?,
        "updatedAt": row.get::<_, String>(7)?,
    }))
}

pub fn list(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope_kind = payload
        .get("scopeKind")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let scope_id = payload
        .get("scopeId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, scope_kind, scope_id, title, content, tags_json, created_at, updated_at
                 FROM rs3_memories
                 WHERE (?1 IS NULL OR scope_kind = ?1)
                   AND (?2 IS NULL OR scope_id = ?2)
                 ORDER BY updated_at DESC
                 LIMIT 500",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![scope_kind, scope_id], row_to_value)
            .map_err(|e| e.to_string())?;
        let items: Vec<Value> = rows
            .flatten()
            .filter(|item| {
                let Some(ref q) = query else {
                    return true;
                };
                item["title"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(q)
                    || item["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(q)
            })
            .collect();
        Ok(json!({ "memories": items }))
    })
}

pub fn create(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope_kind = valid_scope_kind(
        payload
            .get("scopeKind")
            .and_then(Value::as_str)
            .unwrap_or("profile"),
    )?;
    let scope_id = payload
        .get("scopeId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "title is required".to_string())?;
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "content is required".to_string())?;
    let tags = payload
        .get("tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tags_json = serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into());
    let id = format!("mem:{}", uuid::Uuid::new_v4());
    let now = now_iso();

    state.db.with_conn(|conn| {
        ensure_schema(conn)?;
        conn.execute(
            "INSERT INTO rs3_memories (id, scope_kind, scope_id, title, content, tags_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![id, scope_kind, scope_id, title, content, tags_json, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({
            "memory": {
                "id": id,
                "scopeKind": scope_kind,
                "scopeId": scope_id,
                "title": title,
                "content": content,
                "tags": tags,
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
        let existing: Option<(String, String, String, String, String, String)> = conn
            .query_row(
                "SELECT scope_kind, scope_id, title, content, tags_json, created_at FROM rs3_memories WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )
            .ok();
        let Some((scope_kind, scope_id, old_title, old_content, old_tags, created_at)) = existing else {
            return Err(format!("memory {id} not found"));
        };
        let title = payload
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&old_title);
        let content = payload
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&old_content);
        let tags_val = payload
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| Value::Array(arr.clone()))
            .unwrap_or_else(|| serde_json::from_str(&old_tags).unwrap_or_else(|_| json!([])));
        let tags_json = serde_json::to_string(&tags_val).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "UPDATE rs3_memories SET title = ?2, content = ?3, tags_json = ?4, updated_at = ?5 WHERE id = ?1",
            params![id, title, content, tags_json, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({
            "memory": {
                "id": id,
                "scopeKind": scope_kind,
                "scopeId": scope_id,
                "title": title,
                "content": content,
                "tags": tags_val,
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
            .execute("DELETE FROM rs3_memories WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(json!({ "deleted": deleted > 0 }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::test_state;

    #[test]
    fn crud_round_trip_and_query_filter() {
        let (_home, state) = test_state();
        let created = create(
            &state,
            &json!({
                "scopeKind": "project",
                "scopeId": "proj-1",
                "title": "Build rule",
                "content": "Always keep release LTO enabled",
                "tags": ["build", "release"]
            }),
        )
        .unwrap();
        let id = created["memory"]["id"].as_str().unwrap().to_owned();

        let listed = list(&state, &json!({ "scopeKind": "project", "query": "lto" })).unwrap();
        assert_eq!(listed["memories"].as_array().unwrap().len(), 1);

        let updated = update(
            &state,
            &json!({ "id": id, "content": "Always keep release LTO thin" }),
        )
        .unwrap();
        assert_eq!(
            updated["memory"]["content"],
            "Always keep release LTO thin"
        );

        let removed = delete(&state, &json!({ "id": id })).unwrap();
        assert_eq!(removed["deleted"], true);
        let after = list(&state, &json!({})).unwrap();
        assert_eq!(after["memories"].as_array().unwrap().len(), 0);
    }
}
