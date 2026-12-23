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

    /// Builds V2 thread shells from the stored app-thread payloads plus the runs and
    /// item counts, approximating the TypeScript shell projection.
    pub fn threads(&self, archived: bool) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = if archived {
            "SELECT thread_id, payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NOT NULL ORDER BY updated_at DESC"
        } else {
            "SELECT thread_id, payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NULL ORDER BY updated_at DESC"
        };
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(sql) else {
            return out;
        };
        let rows: Vec<(String, String)> = match stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => return out,
        };
        drop(stmt);
        for (thread_id, payload) in rows {
            let Ok(mut v) = serde_json::from_str::<Value>(&payload) else { continue };
            if v.get("id").is_none() {
                continue;
            }
            if v.get("status").is_some() && v.get("itemCount").is_some() {
                out.push(v);
                continue;
            }
            let latest: Option<(String, String, Option<String>, String)> = conn
                .query_row(
                    "SELECT run_id, status, completed_at, requested_at FROM orchestration_v2_projection_runs WHERE thread_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                    params![thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .ok()
                .flatten();
            let item_count: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(item_count), 0) FROM orchestration_v2_projection_turn_item_counts WHERE thread_id = ?1",
                    params![thread_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let obj = v.as_object_mut().unwrap();
            let (latest_run_id, status, active_run_id) = match &latest {
                Some((run_id, status, _, _)) => {
                    let active = matches!(status.as_str(), "preparing" | "queued" | "starting" | "running" | "waiting");
                    (
                        json!(run_id),
                        json!(status),
                        if active { json!(run_id) } else { Value::Null },
                    )
                }
                None => (Value::Null, json!("idle"), Value::Null),
            };
            obj.insert("latestRunId".into(), latest_run_id);
            obj.insert("status".into(), status);
            obj.insert("activeRunId".into(), active_run_id);
            if let Some((_, _, completed, requested)) = &latest {
                obj.entry("latestRunRequestedAt".to_string()).or_insert(json!(requested));
                obj.entry("latestRunCompletedAt".to_string()).or_insert(json!(completed));
            }
            obj.entry("pendingRuntimeRequest".to_string()).or_insert(Value::Null);
            obj.insert("latestVisibleMessage".into(), Value::Null);
            obj.entry("latestUserMessageAt".to_string()).or_insert(Value::Null);
            obj.entry("hasActionableProposedPlan".to_string()).or_insert(json!(false));
            obj.insert("itemCount".into(), json!(item_count.max(0)));
            obj.insert("visibleItemCount".into(), json!(item_count.max(0)));
            for key in ["branch", "worktreePath", "forkedFrom", "activeProviderThreadId", "archivedAt", "settledOverride", "settledAt", "deletedAt"] {
                obj.entry(key.to_string()).or_insert(Value::Null);
            }
            if !obj.contains_key("lineage") {
                obj.insert("lineage".into(), json!({ "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id }));
            }
            out.push(v);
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

    /// Finds the live project whose workspace root is the given root.
    pub fn project_id_by_root(&self, root: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT project_id FROM projection_projects WHERE workspace_root = ?1 AND deleted_at IS NULL LIMIT 1",
            params![root],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    fn payload_rows(conn: &Connection, sql: &str, thread_id: &str) -> Vec<Value> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map(params![thread_id], |r| r.get::<_, String>(0)) {
                for row in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&row) {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    pub fn thread_payload(&self, thread_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    }

    /// Full thread projection assembled from the stored payload rows.
    pub fn thread_projection(&self, thread_id: &str) -> Option<Value> {
        let thread = self.thread_payload(thread_id)?;
        let conn = self.conn.lock().unwrap();
        let rows = |table: &str, order: &str| {
            Self::payload_rows(
                &conn,
                &format!("SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id = ?1 {order}"),
                thread_id,
            )
        };
        let turn_items = rows("turn_items", "ORDER BY ordinal ASC");
        let positions: std::collections::HashMap<String, i64> = {
            let mut m = std::collections::HashMap::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT turn_item_id, ordinal FROM orchestration_v2_turn_item_positions WHERE thread_id = ?1",
            ) {
                if let Ok(it) = stmt.query_map(params![thread_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                    for (id, ord) in it.flatten() {
                        m.insert(id, ord);
                    }
                }
            }
            m
        };
        let mut visible: Vec<Value> = turn_items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let position = positions
                    .get(id)
                    .copied()
                    .or_else(|| item.get("ordinal").and_then(Value::as_i64))
                    .unwrap_or(idx as i64);
                json!({
                    "position": position.max(0),
                    "visibility": "local",
                    "sourceThreadId": thread_id,
                    "sourceItemId": id,
                    "item": item,
                })
            })
            .collect();
        visible.sort_by_key(|v| v.get("position").and_then(Value::as_i64).unwrap_or(0));
        let transfers = Self::payload_rows(
            &conn,
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers WHERE target_thread_id = ?1",
            thread_id,
        );
        let updated_at = thread
            .get("updatedAt")
            .cloned()
            .unwrap_or_else(|| json!(crate::auth::iso(crate::auth::now_ms())));
        Some(json!({
            "thread": thread,
            "runs": rows("runs", "ORDER BY ordinal ASC")
                .into_iter()
                .map(|mut run| {
                    if let Some(obj) = run.as_object_mut() {
                        if !obj.contains_key("modelSelection") {
                            let ms = thread
                                .get("modelSelection")
                                .cloned()
                                .unwrap_or_else(|| json!({ "instanceId": "codex", "model": "gpt-6-luna" }));
                            obj.insert("modelSelection".into(), ms);
                        }
                        obj.entry("providerThreadId").or_insert(Value::Null);
                        obj.entry("activeAttemptId").or_insert(Value::Null);
                        obj.entry("checkpointId").or_insert(Value::Null);
                        obj.entry("contextHandoffId").or_insert(Value::Null);
                        obj.entry("startedAt").or_insert(Value::Null);
                        obj.entry("completedAt").or_insert(Value::Null);
                    }
                    run
                })
                .collect::<Vec<Value>>(),
            "attempts": rows("run_attempts", "ORDER BY attempt_ordinal ASC"),
            "nodes": rows("nodes", ""),
            "subagents": rows("subagents", ""),
            "providerSessions": rows("provider_sessions", ""),
            "providerThreads": rows("provider_threads", ""),
            "providerTurns": rows("provider_turns", "ORDER BY ordinal ASC"),
            "runtimeRequests": rows("runtime_requests", ""),
            "messages": rows("messages", "ORDER BY created_at ASC"),
            "plans": rows("plans", ""),
            "turnItems": turn_items,
            "checkpointScopes": rows("checkpoint_scopes", ""),
            "checkpoints": rows("checkpoints", ""),
            "contextHandoffs": rows("context_handoffs", ""),
            "contextTransfers": transfers,
            "visibleTurnItems": visible,
            "updatedAt": updated_at,
        }))
    }

    /// Shell of one thread (same shape as the shell snapshot entries).
    pub fn thread_shell(&self, thread_id: &str) -> Option<Value> {
        for archived in [false, true] {
            for t in self.threads(archived) {
                if t.get("id").and_then(Value::as_str) == Some(thread_id) {
                    return Some(t);
                }
            }
        }
        None
    }

    fn next_turn_ordinal(conn: &Connection, thread_id: &str) -> i64 {
        conn.query_row(
            "SELECT COALESCE(MAX(ordinal), 1000000) + 1 FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(1_000_001)
    }

    fn append_thread_event(
        conn: &Connection,
        thread_id: &str,
        event_type: &str,
        command_id: &str,
        occurred_at: &str,
        payload: &Value,
    ) -> rusqlite::Result<i64> {
        conn.execute(
            "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json, application_event_version)
             VALUES (?1, 'thread', ?2, COALESCE((SELECT stream_version + 1 FROM orchestration_events WHERE aggregate_kind = 'thread' AND stream_id = ?2 ORDER BY stream_version DESC LIMIT 1), 0), ?3, ?4, ?5, NULL, ?5, 'client', ?6, '{}', 2)",
            params![
                uuid::Uuid::new_v4().to_string(),
                thread_id,
                event_type,
                occurred_at,
                command_id,
                payload.to_string()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Creates a thread row (app-thread payload) and returns the event sequence.
    pub fn create_thread(&self, thread: &Value, command_id: &str, now: &str) -> Result<i64, String> {
        let id = thread.get("id").and_then(Value::as_str).ok_or("thread id missing")?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, active_provider_thread_id, created_at, updated_at, archived_at, deleted_at, payload_json, provider_instance_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?7, NULL, NULL, ?8, ?4)",
            params![
                id,
                thread.get("projectId").and_then(Value::as_str).unwrap_or(""),
                thread.get("title").and_then(Value::as_str).unwrap_or("New thread"),
                thread.get("providerInstanceId").and_then(Value::as_str).unwrap_or("codex"),
                thread.get("runtimeMode").and_then(Value::as_str).unwrap_or("full-access"),
                thread.get("interactionMode").and_then(Value::as_str).unwrap_or("default"),
                now,
                thread.to_string()
            ],
        )
        .map_err(|e| e.to_string())?;
        Self::append_thread_event(&conn, id, "thread.created", command_id, now, thread).map_err(|e| e.to_string())
    }

    /// Stores a user message plus its turn item and a queued run. Returns (sequence, run ordinal).
    pub fn add_user_message(
        &self,
        thread_id: &str,
        message_id: &str,
        text: &str,
        command_id: &str,
        now: &str,
    ) -> Result<(i64, i64, String), String> {
        let thread = self.thread_payload(thread_id).unwrap_or(Value::Null);
        let model_selection = thread
            .get("modelSelection")
            .cloned()
            .unwrap_or_else(|| json!({ "instanceId": "codex", "model": "gpt-6-luna" }));
        let provider_instance = thread
            .get("providerInstanceId")
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .to_string();
        let conn = self.conn.lock().unwrap();
        let ordinal: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(1);
        let run_id = format!("run:thread:{thread_id}:ordinal:{ordinal}");
        let root_node = format!("node:run:run%3Athread%3A{thread_id}%3Aordinal%3A{ordinal}:root");
        let message = json!({
            "createdBy": "user", "creationSource": "web", "id": message_id, "threadId": thread_id,
            "runId": run_id, "nodeId": root_node, "role": "user", "text": text, "attachments": [],
            "streaming": false, "createdAt": now, "updatedAt": now,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, 'user', 0, ?5, ?5, ?6)",
            params![message_id, thread_id, run_id, root_node, now, message.to_string()],
        ).map_err(|e| e.to_string())?;
        let item_ordinal = Self::next_turn_ordinal(&conn, thread_id);
        let item = json!({
            "id": format!("turn-item:message:{message_id}"), "threadId": thread_id, "runId": run_id, "nodeId": root_node,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": item_ordinal, "status": "completed", "title": null, "startedAt": now, "completedAt": now, "updatedAt": now,
            "createdBy": "user", "creationSource": "web", "type": "user_message", "messageId": message_id,
            "inputIntent": "turn_start", "text": text, "attachments": [],
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, 'user_message', 'completed', ?6, ?7)",
            params![format!("turn-item:message:{message_id}"), thread_id, run_id, root_node, item_ordinal, now, item.to_string()],
        ).map_err(|e| e.to_string())?;
        let run = json!({
            "id": run_id, "threadId": thread_id, "ordinal": ordinal, "providerInstanceId": provider_instance,
            "modelSelection": model_selection, "providerThreadId": null, "activeAttemptId": null,
            "userMessageId": message_id, "rootNodeId": root_node, "status": "running", "queuePosition": null,
            "requestedAt": now, "startedAt": now, "completedAt": null, "checkpointId": null, "contextHandoffId": null,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id) VALUES (?1, ?2, ?3, 'codex', 'running', ?4, ?5, 'codex')",
            params![run_id, thread_id, ordinal, now, run.to_string()],
        ).map_err(|e| e.to_string())?;
        let node = json!({
            "id": root_node, "threadId": thread_id, "runId": run_id, "parentNodeId": null, "rootNodeId": root_node,
            "kind": "root_turn", "status": "running", "countsForRun": true, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": now, "completedAt": null,
        });
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_nodes (node_id, thread_id, run_id, parent_node_id, root_node_id, kind, status, started_at, payload_json) VALUES (?1, ?2, ?3, NULL, ?1, 'root_turn', 'running', ?4, ?5)",
            params![root_node, thread_id, run_id, now, node.to_string()],
        );
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
            params![thread_id, format!("turn-item:message:{message_id}"), item_ordinal],
        );
        let seq = Self::append_thread_event(&conn, thread_id, "message.updated", command_id, now, &message).map_err(|e| e.to_string())?;
        Ok((seq, ordinal, run_id))
    }

    /// Stores the assistant reply, completes the run and bumps item counts.
    pub fn add_assistant_message(
        &self,
        thread_id: &str,
        run_id: &str,
        text: &str,
        status: &str,
        now: &str,
    ) -> Result<i64, String> {
        let conn = self.conn.lock().unwrap();
        let message_id = format!("message:rs3:{}", uuid::Uuid::new_v4());
        let root_node: Option<String> = conn
            .query_row(
                "SELECT json_extract(payload_json, '$.rootNodeId') FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                params![run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();
        let message = json!({
            "createdBy": "agent", "creationSource": "provider", "id": message_id, "threadId": thread_id,
            "runId": run_id, "nodeId": root_node, "role": "assistant", "text": text, "attachments": [],
            "streaming": false, "createdAt": now, "updatedAt": now,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, 'assistant', 0, ?5, ?5, ?6)",
            params![message_id, thread_id, run_id, root_node, now, message.to_string()],
        ).map_err(|e| e.to_string())?;
        let item_ordinal = Self::next_turn_ordinal(&conn, thread_id);
        let item = json!({
            "id": format!("turn-item:message:{message_id}"), "threadId": thread_id, "runId": run_id, "nodeId": root_node,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": item_ordinal, "status": "completed", "title": null, "startedAt": now, "completedAt": now, "updatedAt": now,
            "type": "assistant_message", "phase": "final_answer", "messageId": message_id, "text": text, "streaming": false,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, 'assistant_message', 'completed', ?6, ?7)",
            params![format!("turn-item:message:{message_id}"), thread_id, run_id, root_node, item_ordinal, now, item.to_string()],
        ).map_err(|e| e.to_string())?;
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
            params![thread_id, format!("turn-item:message:{message_id}"), item_ordinal],
        );
        if let Some(node_id) = root_node.as_deref() {
            let _ = conn.execute(
                "UPDATE orchestration_v2_projection_nodes SET status = ?2, completed_at = ?3, payload_json = json_set(payload_json, '$.status', ?2, '$.completedAt', ?3) WHERE node_id = ?1",
                params![node_id, status, now],
            );
        }
        if let Ok(payload) = conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id = ?1",
            params![run_id],
            |r| r.get::<_, String>(0),
        ) {
            if let Ok(mut run) = serde_json::from_str::<Value>(&payload) {
                run["status"] = json!(status);
                run["completedAt"] = json!(now);
                let _ = conn.execute(
                    "UPDATE orchestration_v2_projection_runs SET status = ?2, completed_at = ?3, payload_json = ?4 WHERE run_id = ?1",
                    params![run_id, status, now, run.to_string()],
                );
            }
        }
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_item_counts (thread_id, run_key, item_count) VALUES (?1, ?2, ?3)",
            params![thread_id, run_id, count],
        );
        let _ = conn.execute(
            "UPDATE orchestration_v2_projection_threads SET updated_at = ?2, payload_json = json_set(payload_json, '$.updatedAt', ?2) WHERE thread_id = ?1",
            params![thread_id, now],
        );
        Self::append_thread_event(&conn, thread_id, "message.updated", "", now, &message).map_err(|e| e.to_string())
    }

    /// Provider thread id (native codex thread) remembered for a thread, if any.
    pub fn native_thread_id(&self, thread_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT active_provider_thread_id FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
        .filter(|s| s.starts_with("rs3-native:"))
        .map(|s| s.trim_start_matches("rs3-native:").to_string())
    }

    pub fn set_native_thread_id(&self, thread_id: &str, native: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id = ?2 WHERE thread_id = ?1",
            params![thread_id, format!("rs3-native:{native}")],
        );
    }

    /// Simple thread metadata commands: archive, unarchive, delete, rename, visit, settle, unsettle, pin, unpin.
    pub fn thread_command(&self, cmd: &Value, now: &str) -> Result<i64, String> {
        let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
        let thread_id = cmd.get("threadId").and_then(Value::as_str).ok_or("threadId is required")?.to_string();
        let command_id = cmd.get("commandId").and_then(Value::as_str).unwrap_or("").to_string();
        let conn = self.conn.lock().unwrap();
        let err = |e: rusqlite::Error| e.to_string();
        match kind {
            "thread.archive" => {
                conn.execute("UPDATE orchestration_v2_projection_threads SET archived_at = ?2, payload_json = json_set(payload_json, '$.archivedAt', ?2) WHERE thread_id = ?1", params![thread_id, now]).map_err(err)?;
            }
            "thread.unarchive" => {
                conn.execute("UPDATE orchestration_v2_projection_threads SET archived_at = NULL, payload_json = json_set(payload_json, '$.archivedAt', NULL) WHERE thread_id = ?1", params![thread_id]).map_err(err)?;
            }
            "thread.delete" => {
                conn.execute("UPDATE orchestration_v2_projection_threads SET deleted_at = ?2, payload_json = json_set(payload_json, '$.deletedAt', ?2) WHERE thread_id = ?1", params![thread_id, now]).map_err(err)?;
            }
            "thread.metadata.update" => {
                if let Some(title) = cmd.get("title").and_then(Value::as_str) {
                    conn.execute("UPDATE orchestration_v2_projection_threads SET title = ?2, updated_at = ?3, payload_json = json_set(payload_json, '$.title', ?2, '$.updatedAt', ?3) WHERE thread_id = ?1", params![thread_id, title, now]).map_err(err)?;
                }
            }
            "thread.visit" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.lastVisitedAt', ?2) WHERE thread_id = ?1", params![thread_id, now]);
            }
            "thread.settle" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.settledOverride', 'settled', '$.settledAt', ?2) WHERE thread_id = ?1", params![thread_id, now]);
            }
            "thread.unsettle" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.settledOverride', NULL, '$.settledAt', NULL) WHERE thread_id = ?1", params![thread_id]);
            }
            "thread.pin" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.pinnedAt', ?2) WHERE thread_id = ?1", params![thread_id, now]);
            }
            "thread.unpin" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.pinnedAt', NULL) WHERE thread_id = ?1", params![thread_id]);
            }
            "thread.stop" => {
                let _ = conn.execute("UPDATE orchestration_v2_projection_runs SET status = 'interrupted' WHERE thread_id = ?1 AND status IN ('preparing','queued','starting','running','waiting')", params![thread_id]);
            }
            _ => {}
        }
        Self::append_thread_event(&conn, &thread_id, kind, &command_id, now, cmd).map_err(err)
    }

    /// Project roots and thread worktrees, used to bound which files asset URLs may serve.
    pub fn asset_roots(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut roots = Vec::new();
        for (sql, col) in [
            ("SELECT workspace_root FROM projection_projects WHERE deleted_at IS NULL", 0),
            ("SELECT json_extract(payload_json, '$.worktreePath') FROM orchestration_v2_projection_threads", 0),
        ] {
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(it) = stmt.query_map([], |r| r.get::<_, Option<String>>(col)) {
                    roots.extend(it.flatten().flatten().filter(|s| !s.is_empty()));
                }
            }
        }
        roots
    }

    pub fn project_root(&self, project_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn storage_pages(&self) -> Result<(u64, u64, bool), String> {
        let conn = self.conn.lock().unwrap();
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap_or(0);
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
        let auto: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap_or(0);
        Ok((
            (page_count.max(0) as u64) * (page_size.max(0) as u64),
            (free.max(0) as u64) * (page_size.max(0) as u64),
            auto == 2,
        ))
    }

    pub fn auto_vacuum(&self) -> Result<i64, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .map_err(|e| e.to_string())
    }

    pub fn session_has_scope(&self, session_id: &str, scope: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT scopes FROM auth_sessions WHERE session_id = ?1 AND revoked_at IS NULL",
                params![session_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        raw.map(|s| parse_scopes(&s).iter().any(|item| item == scope)).unwrap_or(false)
    }

    pub fn deleted_checkpoint_targets(&self) -> Vec<(String, Option<String>, Option<String>, Option<String>, Option<String>)> {
        let conn = self.conn.lock().unwrap();
        let sql = r#"
            WITH RECURSIVE retained_checkpoint_threads(thread_id) AS (
              SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
              UNION
              SELECT json_extract(t.payload_json, '$.forkedFrom.threadId')
              FROM orchestration_v2_projection_threads t
              JOIN retained_checkpoint_threads retained ON retained.thread_id = t.thread_id
              WHERE json_extract(t.payload_json, '$.forkedFrom.type') = 'run'
            )
            SELECT t.thread_id,
              json_extract(t.payload_json, '$.worktreePath'),
              p.workspace_root,
              s.scope_id,
              json_extract(s.payload_json, '$.cwd')
            FROM orchestration_v2_projection_threads t
            LEFT JOIN projection_projects p ON p.project_id = t.project_id
            LEFT JOIN orchestration_v2_projection_checkpoint_scopes s ON s.thread_id = t.thread_id
            WHERE t.deleted_at IS NOT NULL
              AND NOT EXISTS (SELECT 1 FROM retained_checkpoint_threads WHERE thread_id = t.thread_id)
              AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_effect_outbox e
                WHERE e.thread_id = t.thread_id AND e.status IN ('pending', 'running')
              )
        "#;
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn list_pairing_links(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT id, scopes, subject, label, created_at, expires_at FROM auth_pairing_links WHERE revoked_at IS NULL AND consumed_at IS NULL ORDER BY created_at DESC";
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        });
        let Ok(rows) = rows else { return Vec::new() };
        rows.flatten()
            .filter(|(_, _, subject, _, _, _)| {
                subject != "administrative-bootstrap" && !subject.starts_with("mcp-approval:")
            })
            .map(|(id, scopes, subject, label, created, expires)| {
                let permissions = parse_scopes(&scopes);
                let mut link = json!({
                    "id": id,
                    "scopes": crate::server_core::legacy_scopes(&permissions),
                    "permissions": permissions,
                    "subject": subject,
                    "createdAt": created,
                    "expiresAt": expires,
                });
                if let Some(label) = label.filter(|s| !s.is_empty()) {
                    link["label"] = json!(label);
                }
                link
            })
            .collect()
    }

    pub fn list_client_sessions(&self, current_session_id: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT session_id, subject, scopes, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at FROM auth_sessions WHERE revoked_at IS NULL ORDER BY issued_at DESC";
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, String>(11)?,
                r.get::<_, Option<String>>(12)?,
            ))
        });
        let Ok(rows) = rows else { return Vec::new() };
        rows.flatten()
            .map(|(session_id, subject, scopes, method, label, ip, ua, device, os, browser, issued, expires, last)| {
                let permissions = parse_scopes(&scopes);
                let mut client = json!({ "deviceType": if device.is_empty() { "unknown" } else { device.as_str() } });
                if let Some(v) = label.filter(|s| !s.is_empty()) { client["label"] = json!(v); }
                if let Some(v) = ip.filter(|s| !s.is_empty()) { client["ipAddress"] = json!(v); }
                if let Some(v) = ua.filter(|s| !s.is_empty()) { client["userAgent"] = json!(v); }
                if let Some(v) = os.filter(|s| !s.is_empty()) { client["os"] = json!(v); }
                if let Some(v) = browser.filter(|s| !s.is_empty()) { client["browser"] = json!(v); }
                json!({
                    "sessionId": session_id,
                    "subject": subject,
                    "scopes": crate::server_core::legacy_scopes(&permissions),
                    "permissions": permissions,
                    "method": method,
                    "client": client,
                    "issuedAt": issued,
                    "expiresAt": expires,
                    "lastConnectedAt": last,
                    "connected": last.is_some(),
                    "current": session_id == current_session_id,
                })
            })
            .collect()
    }

    pub fn list_connect_devices(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT proof_key_thumbprint, client_json, approved_at FROM auth_connect_devices";
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        });
        let Ok(rows) = rows else { return Vec::new() };
        rows.flatten()
            .map(|(thumb, client_json, approved)| {
                let code = thumb.chars().take(6).collect::<String>().to_uppercase();
                let mut device = json!({
                    "proofKeyThumbprint": thumb,
                    "verificationCode": if code.is_empty() { "------".into() } else { code },
                    "approvedAt": approved,
                });
                if let Some(raw) = client_json {
                    if let Ok(client) = serde_json::from_str::<Value>(&raw) {
                        device["client"] = client;
                    }
                }
                device
            })
            .collect()
    }

    pub fn turn_item(&self, thread_id: &str, turn_item_id: &str) -> Option<(String, String, String, String, Value)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT type, status, COALESCE(run_id, ''), COALESCE(node_id, ''), payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread_id, turn_item_id],
            |r| {
                let payload: String = r.get(4)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    serde_json::from_str(&payload).unwrap_or(Value::Null),
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn update_turn_item(&self, thread_id: &str, turn_item_id: &str, payload: &Value, status: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?3, status = ?4, updated_at = ?5 WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread_id, turn_item_id, payload.to_string(), status, crate::auth::iso(crate::auth::now_ms())],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn run_terminal(&self, run_id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        matches!(
            status.as_deref(),
            Some("completed" | "failed" | "interrupted" | "cancelled" | "canceled")
        )
    }

    pub fn insert_agent_feedback(
        &self,
        id: &str,
        thread_id: &str,
        run_id: &str,
        created_at: &str,
        kind: &str,
        subject: &str,
        expected: &str,
        actual: &str,
        workaround: &str,
        user_requested: bool,
        trace: Option<&str>,
        source: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO agent_feedback (id, thread_id, run_id, created_at, kind, subject, expected, actual, workaround, user_requested, trace, source, sent) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)",
            params![id, thread_id, run_id, created_at, kind, subject, expected, actual, workaround, if user_requested { 1 } else { 0 }, trace, source],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

fn parse_scopes(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_else(|_| {
        crate::auth::PERMISSIONS.iter().map(|s| (*s).to_string()).collect()
    })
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
}
