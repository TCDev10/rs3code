use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = include_str!("../assets/schema.sql");

pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// Opens <t3Home>/userdata/statev2.sqlite, the same file the TypeScript
    /// server uses. A missing or empty file gets the full current schema.
    /// An existing database is opened as-is and never migrated destructively.
    pub fn open(t3_home: &Path) -> Result<Self, String> {
        let dir = t3_home.join("userdata");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create userdata dir {}: {e}", dir.display()))?;
        let path = dir.join("statev2.sqlite");
        let fresh = !path.exists()
            || std::fs::metadata(&path).map(|m| m.len() == 0).unwrap_or(true);
        let conn = Connection::open(&path)
            .map_err(|e| format!("cannot open database {}: {e}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        let has_tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'projection_projects'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if fresh || has_tables == 0 {
            conn.execute_batch(SCHEMA)
                .map_err(|e| format!("cannot create schema: {e}"))?;
            eprintln!("[rs3-server] created fresh database {}", path.display());
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Self {
            conn: Mutex::new(conn),
        }
    }

    pub fn insert_session(
        &self,
        session_id: &str,
        method: &str,
        issued_at: &str,
        expires_at: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO auth_sessions (session_id, subject, scopes, method, client_device_type, issued_at, expires_at) VALUES (?1, 'desktop-bootstrap', ?2, ?3, 'desktop', ?4, ?5)",
            params![
                session_id,
                serde_json::to_string(&crate::auth::PERMISSIONS).unwrap(),
                method,
                issued_at,
                expires_at
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn session_active(&self, session_id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let revoked: Option<Option<String>> = conn
            .query_row(
                "SELECT revoked_at FROM auth_sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .unwrap_or(None);
        match revoked {
            // Unknown sessions (for example issued by the TypeScript server
            // before it stored them) are accepted if the signature is valid.
            None => true,
            Some(revoked_at) => revoked_at.is_none(),
        }
    }

    pub fn environment_id(&self, t3_home: &Path) -> String {
        let path = t3_home.join("environment-id");
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let _ = std::fs::write(&path, format!("{id}\n"));
        id
    }

    pub fn projects(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT project_id, title, workspace_root, scripts_json, created_at, updated_at, default_model_selection_json, default_thread_env_mode, favicon_path, auto_pull, project_icon_json, pinned_at, archived_at, has_custom_title, tracked_folders_json FROM projection_projects WHERE deleted_at IS NULL ORDER BY created_at",
        ) else {
            return out;
        };
        let rows = stmt.query_map([], |r| {
            let parse = |s: Option<String>| -> Value {
                s.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or(Value::Null)
            };
            let scripts: String = r.get(3)?;
            let tracked: String = r.get(14)?;
            let mut p = json!({
                "id": r.get::<_, String>(0)?,
                "title": r.get::<_, String>(1)?,
                "workspaceRoot": r.get::<_, String>(2)?,
                "defaultModelSelection": parse(r.get::<_, Option<String>>(6)?),
                "scripts": serde_json::from_str::<Value>(&scripts).unwrap_or(json!([])),
                "autoPull": r.get::<_, i64>(9)? != 0,
                "hasCustomTitle": r.get::<_, i64>(13)? != 0,
                "trackedFolders": serde_json::from_str::<Value>(&tracked).unwrap_or(json!([])),
                "pinnedAt": r.get::<_, Option<String>>(11)?,
                "archivedAt": r.get::<_, Option<String>>(12)?,
                "createdAt": r.get::<_, String>(4)?,
                "updatedAt": r.get::<_, String>(5)?,
            });
            if let Some(mode) = r.get::<_, Option<String>>(7)? {
                p["defaultThreadEnvMode"] = json!(mode);
            }
            if let Some(fav) = r.get::<_, Option<String>>(8)? {
                p["faviconPath"] = json!(fav);
            }
            let icon = parse(r.get::<_, Option<String>>(10)?);
            if !icon.is_null() {
                p["projectIcon"] = icon;
            }
            Ok(p)
        });
        if let Ok(rows) = rows {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out
    }

    /// V2 thread shells are stored as JSON payloads by the TypeScript server.
    /// Rows whose payload is not a shell object are skipped.
    pub fn threads(&self, archived: bool) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = if archived {
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NOT NULL ORDER BY updated_at DESC"
        } else {
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NULL ORDER BY updated_at DESC"
        };
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(sql) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for row in rows.flatten() {
                if let Ok(v) = serde_json::from_str::<Value>(&row) {
                    if v.get("id").is_some() {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    pub fn max_sequence(&self) -> i64 {
        let conn = self.conn.lock().unwrap();
        // Same high-water mark as the TS server's latestApplicationSequence.
        conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events WHERE aggregate_kind = 'project' OR (application_event_version = 2 AND aggregate_kind = 'thread')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    /// One project shell (same shape as the projects() list), or None.
    pub fn project(&self, project_id: &str) -> Option<Value> {
        self.projects().into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(project_id))
    }

    pub fn project_http(&self, project_id: &str) -> Option<Value> {
        let mut p = self.project(project_id)?;
        p["deletedAt"] = Value::Null;
        Some(p)
    }

    fn append_project_event(
        conn: &Connection,
        project_id: &str,
        event_type: &str,
        command_id: &str,
        occurred_at: &str,
        payload: &Value,
    ) -> rusqlite::Result<i64> {
        conn.execute(
            "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json, application_event_version)
             VALUES (?1, 'project', ?2, COALESCE((SELECT stream_version + 1 FROM orchestration_events WHERE aggregate_kind = 'project' AND stream_id = ?2 ORDER BY stream_version DESC LIMIT 1), 0), ?3, ?4, ?5, NULL, ?5, 'client', ?6, '{}', 2)",
            params![
                uuid::Uuid::new_v4().to_string(),
                project_id,
                event_type,
                occurred_at,
                command_id,
                payload.to_string()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Applies a project mutation from POST /api/projects/mutate.
    /// Returns Ok((sequence, removed)) or Err(message).
    pub fn mutate_project(&self, m: &Value, now: &str) -> Result<(i64, bool), String> {
        let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
        let command_id = m.get("commandId").and_then(Value::as_str).unwrap_or("").to_string();
        let project_id = m
            .get("projectId")
            .and_then(Value::as_str)
            .ok_or("projectId is required")?
            .to_string();
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
                params![project_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        let err = |e: rusqlite::Error| e.to_string();
        match kind {
            "project.create" => {
                let title = m.get("title").and_then(Value::as_str).ok_or("title is required")?;
                let root = m
                    .get("workspaceRoot")
                    .and_then(Value::as_str)
                    .ok_or("workspaceRoot is required")?;
                if m.get("createWorkspaceRootIfMissing").and_then(Value::as_bool) == Some(true) {
                    let _ = std::fs::create_dir_all(root);
                }
                let scripts = m.get("scripts").cloned().unwrap_or_else(|| json!([]));
                let tracked = m.get("trackedFolders").cloned().unwrap_or_else(|| json!([]));
                let model = m.get("defaultModelSelection").filter(|v| !v.is_null()).map(|v| v.to_string());
                conn.execute(
                    "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, default_model_selection_json, tracked_folders_json, has_custom_title)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, ?6, ?7, 1)
                     ON CONFLICT(project_id) DO UPDATE SET title = excluded.title, workspace_root = excluded.workspace_root, scripts_json = excluded.scripts_json, updated_at = excluded.updated_at, deleted_at = NULL, default_model_selection_json = excluded.default_model_selection_json, tracked_folders_json = excluded.tracked_folders_json",
                    params![project_id, title, root, scripts.to_string(), now, model, tracked.to_string()],
                )
                .map_err(err)?;
                let payload = json!({
                    "projectId": project_id, "title": title, "workspaceRoot": root,
                    "defaultModelSelection": m.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
                    "faviconPath": null, "projectIcon": null, "scripts": scripts,
                    "createdAt": now, "updatedAt": now,
                });
                let seq = Self::append_project_event(&conn, &project_id, "project.created", &command_id, now, &payload).map_err(err)?;
                Ok((seq, false))
            }
            "project.update" => {
                if !exists {
                    return Err(format!("Project '{project_id}' does not exist."));
                }
                if let Some(t) = m.get("title").and_then(Value::as_str) {
                    conn.execute(
                        "UPDATE projection_projects SET title = ?2, has_custom_title = 1, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, t, now],
                    ).map_err(err)?;
                }
                if let Some(t) = m.get("workspaceRoot").and_then(Value::as_str) {
                    conn.execute(
                        "UPDATE projection_projects SET workspace_root = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, t, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("defaultModelSelection") {
                    let sv = if v.is_null() { None } else { Some(v.to_string()) };
                    conn.execute(
                        "UPDATE projection_projects SET default_model_selection_json = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, sv, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("autoPull").and_then(Value::as_bool) {
                    conn.execute(
                        "UPDATE projection_projects SET auto_pull = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, v as i64, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("projectIcon") {
                    let sv = if v.is_null() { None } else { Some(v.to_string()) };
                    conn.execute(
                        "UPDATE projection_projects SET project_icon_json = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, sv, now],
                    ).map_err(err)?;
                }
                let seq = Self::append_project_event(&conn, &project_id, "project.meta-updated", &command_id, now, m).map_err(err)?;
                Ok((seq, false))
            }
            "project.delete" => {
                if !exists {
                    return Err(format!("Project '{project_id}' does not exist."));
                }
                conn.execute(
                    "UPDATE projection_projects SET deleted_at = ?2, updated_at = ?2 WHERE project_id = ?1",
                    params![project_id, now],
                ).map_err(err)?;
                let payload = json!({ "projectId": project_id, "deletedAt": now });
                let seq = Self::append_project_event(&conn, &project_id, "project.deleted", &command_id, now, &payload).map_err(err)?;
                Ok((seq, true))
            }
            other => Err(format!("unsupported project mutation '{other}'")),
        }
    }
}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_creates_all_tables() {
        let db = Database::open_in_memory();
        let conn = db.conn.lock().unwrap();
        let migrations: i64 = conn
            .query_row("SELECT MAX(migration_id) FROM effect_sql_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(migrations, 135);
        let projects: i64 = conn
            .query_row("SELECT count(*) FROM projection_projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(projects, 0);
    }

    #[test]
    fn sessions_roundtrip() {
        let db = Database::open_in_memory();
        db.insert_session("s1", "browser-session-cookie", "a", "b").unwrap();
        assert!(db.session_active("s1"));
        assert!(db.session_active("unknown"));
    }
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_creates_all_tables() {
        let db = Database::open_in_memory();
        let conn = db.conn.lock().unwrap();
        let migrations: i64 = conn
            .query_row("SELECT MAX(migration_id) FROM effect_sql_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(migrations, 135);
        let projects: i64 = conn
            .query_row("SELECT count(*) FROM projection_projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(projects, 0);
    }

    #[test]
    fn sessions_roundtrip() {
        let db = Database::open_in_memory();
        db.insert_session("s1", "browser-session-cookie", "a", "b").unwrap();
        assert!(db.session_active("s1"));
        assert!(db.session_active("unknown"));
    }

    /// One project shell (same shape as the projects() list), or None.
    pub fn project(&self, project_id: &str) -> Option<Value> {
        self.projects().into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(project_id))
    }

    pub fn project_http(&self, project_id: &str) -> Option<Value> {
        let mut p = self.project(project_id)?;
        p["deletedAt"] = Value::Null;
        Some(p)
    }

    fn append_project_event(
        conn: &Connection,
        project_id: &str,
        event_type: &str,
        command_id: &str,
        occurred_at: &str,
        payload: &Value,
    ) -> rusqlite::Result<i64> {
        conn.execute(
            "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json, application_event_version)
             VALUES (?1, 'project', ?2, COALESCE((SELECT stream_version + 1 FROM orchestration_events WHERE aggregate_kind = 'project' AND stream_id = ?2 ORDER BY stream_version DESC LIMIT 1), 0), ?3, ?4, ?5, NULL, ?5, 'client', ?6, '{}', 2)",
            params![
                uuid::Uuid::new_v4().to_string(),
                project_id,
                event_type,
                occurred_at,
                command_id,
                payload.to_string()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Applies a project mutation from POST /api/projects/mutate.
    /// Returns Ok((sequence, removed)) or Err(message).
    pub fn mutate_project(&self, m: &Value, now: &str) -> Result<(i64, bool), String> {
        let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
        let command_id = m.get("commandId").and_then(Value::as_str).unwrap_or("").to_string();
        let project_id = m
            .get("projectId")
            .and_then(Value::as_str)
            .ok_or("projectId is required")?
            .to_string();
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
                params![project_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        let err = |e: rusqlite::Error| e.to_string();
        match kind {
            "project.create" => {
                let title = m.get("title").and_then(Value::as_str).ok_or("title is required")?;
                let root = m
                    .get("workspaceRoot")
                    .and_then(Value::as_str)
                    .ok_or("workspaceRoot is required")?;
                if m.get("createWorkspaceRootIfMissing").and_then(Value::as_bool) == Some(true) {
                    let _ = std::fs::create_dir_all(root);
                }
                let scripts = m.get("scripts").cloned().unwrap_or_else(|| json!([]));
                let tracked = m.get("trackedFolders").cloned().unwrap_or_else(|| json!([]));
                let model = m.get("defaultModelSelection").filter(|v| !v.is_null()).map(|v| v.to_string());
                conn.execute(
                    "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, default_model_selection_json, tracked_folders_json, has_custom_title)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, ?6, ?7, 1)
                     ON CONFLICT(project_id) DO UPDATE SET title = excluded.title, workspace_root = excluded.workspace_root, scripts_json = excluded.scripts_json, updated_at = excluded.updated_at, deleted_at = NULL, default_model_selection_json = excluded.default_model_selection_json, tracked_folders_json = excluded.tracked_folders_json",
                    params![project_id, title, root, scripts.to_string(), now, model, tracked.to_string()],
                )
                .map_err(err)?;
                let payload = json!({
                    "projectId": project_id, "title": title, "workspaceRoot": root,
                    "defaultModelSelection": m.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
                    "faviconPath": null, "projectIcon": null, "scripts": scripts,
                    "createdAt": now, "updatedAt": now,
                });
                let seq = Self::append_project_event(&conn, &project_id, "project.created", &command_id, now, &payload).map_err(err)?;
                Ok((seq, false))
            }
            "project.update" => {
                if !exists {
                    return Err(format!("Project '{project_id}' does not exist."));
                }
                if let Some(t) = m.get("title").and_then(Value::as_str) {
                    conn.execute(
                        "UPDATE projection_projects SET title = ?2, has_custom_title = 1, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, t, now],
                    ).map_err(err)?;
                }
                if let Some(t) = m.get("workspaceRoot").and_then(Value::as_str) {
                    conn.execute(
                        "UPDATE projection_projects SET workspace_root = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, t, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("defaultModelSelection") {
                    let sv = if v.is_null() { None } else { Some(v.to_string()) };
                    conn.execute(
                        "UPDATE projection_projects SET default_model_selection_json = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, sv, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("autoPull").and_then(Value::as_bool) {
                    conn.execute(
                        "UPDATE projection_projects SET auto_pull = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, v as i64, now],
                    ).map_err(err)?;
                }
                if let Some(v) = m.get("projectIcon") {
                    let sv = if v.is_null() { None } else { Some(v.to_string()) };
                    conn.execute(
                        "UPDATE projection_projects SET project_icon_json = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, sv, now],
                    ).map_err(err)?;
                }
                let seq = Self::append_project_event(&conn, &project_id, "project.meta-updated", &command_id, now, m).map_err(err)?;
                Ok((seq, false))
            }
            "project.delete" => {
                if !exists {
                    return Err(format!("Project '{project_id}' does not exist."));
                }
                conn.execute(
                    "UPDATE projection_projects SET deleted_at = ?2, updated_at = ?2 WHERE project_id = ?1",
                    params![project_id, now],
                ).map_err(err)?;
                let payload = json!({ "projectId": project_id, "deletedAt": now });
                let seq = Self::append_project_event(&conn, &project_id, "project.deleted", &command_id, now, &payload).map_err(err)?;
                Ok((seq, true))
            }
            other => Err(format!("unsupported project mutation '{other}'")),
        }
    }
}
