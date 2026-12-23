use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = include_str!("../assets/schema.sql");

pub struct Database {
    conn: Mutex<Connection>,
}

#[derive(Clone, Debug)]
pub struct AuthSessionRow {
    pub session_id: String,
    pub subject: String,
    pub scopes: String,
    pub method: String,
    pub client_label: Option<String>,
    pub client_ip_address: Option<String>,
    pub client_user_agent: Option<String>,
    pub client_device_type: String,
    pub client_os: Option<String>,
    pub client_browser: Option<String>,
    pub issued_at: String,
    pub expires_at: String,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PairingLinkRow {
    pub id: String,
    pub credential: String,
    pub method: String,
    pub scopes: String,
    pub subject: String,
    pub label: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub proof_key_thumbprint: Option<String>,
    pub requires_connect_approval: bool,
    pub requested_client_json: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PairingLinkStatus {
    pub link: PairingLinkRow,
    pub consumed_at: Option<String>,
    pub revoked_at: Option<String>,
    pub connect_approved: bool,
}

fn pairing_link_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PairingLinkRow> {
    Ok(PairingLinkRow {
        id: r.get(0)?,
        credential: r.get(1)?,
        method: r.get(2)?,
        scopes: r.get(3)?,
        subject: r.get(4)?,
        label: r.get(5)?,
        created_at: r.get(6)?,
        expires_at: r.get(7)?,
        proof_key_thumbprint: r.get(8)?,
        requires_connect_approval: r.get::<_, i64>(9)? != 0,
        requested_client_json: r.get(10)?,
    })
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

    pub fn insert_auth_session(&self, row: &AuthSessionRow) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO auth_sessions (
                session_id, subject, scopes, method, client_label, client_ip_address,
                client_user_agent, client_device_type, client_os, client_browser,
                issued_at, expires_at, proof_key_thumbprint
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                row.session_id,
                row.subject,
                row.scopes,
                row.method,
                row.client_label,
                row.client_ip_address,
                row.client_user_agent,
                row.client_device_type,
                row.client_os,
                row.client_browser,
                row.issued_at,
                row.expires_at,
                row.proof_key_thumbprint,
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn session_proof_key(&self, session_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT proof_key_thumbprint FROM auth_sessions WHERE session_id = ?1",
            params![session_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
    }

    pub fn revoke_session(&self, session_id: &str, revoked_at: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1 AND revoked_at IS NULL",
            params![session_id, revoked_at],
        )
        .map(|n| n > 0)
        .map_err(|e| e.to_string())
    }

    pub fn revoke_sessions_except(&self, session_id: &str, revoked_at: &str) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id <> ?1 AND revoked_at IS NULL",
            params![session_id, revoked_at],
        )
        .map_err(|e| e.to_string())
    }

    pub fn revoke_sessions_by_proof_key(
        &self,
        proof_key_thumbprint: &str,
        revoked_at: &str,
    ) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE proof_key_thumbprint = ?1 AND revoked_at IS NULL",
            params![proof_key_thumbprint, revoked_at],
        )
        .map_err(|e| e.to_string())
    }

    pub fn replace_active_sessions_for_subject_method(
        &self,
        subject: &str,
        method: &str,
        revoked_at: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?3 WHERE subject = ?1 AND method = ?2 AND revoked_at IS NULL",
            params![subject, method, revoked_at],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn insert_pairing_link(&self, row: &PairingLinkRow) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO auth_pairing_links (
                id, credential, method, scopes, subject, label, created_at, expires_at,
                proof_key_thumbprint, requires_connect_approval
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.id,
                row.credential,
                row.method,
                row.scopes,
                row.subject,
                row.label,
                row.created_at,
                row.expires_at,
                row.proof_key_thumbprint,
                if row.requires_connect_approval { 1 } else { 0 },
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn consume_pairing_link(
        &self,
        credential: &str,
        proof_key_thumbprint: Option<&str>,
        requested_scopes: Option<&[String]>,
        required_scopes: Option<&[String]>,
        allowed_subject: Option<&str>,
        now: &str,
    ) -> Result<Option<PairingLinkRow>, String> {
        let conn = self.conn.lock().unwrap();
        let requested_json = requested_scopes
            .map(|s| serde_json::to_string(s).unwrap_or_else(|_| "[]".into()))
            .unwrap_or_else(|| "[]".into());
        let required_json = required_scopes
            .map(|s| serde_json::to_string(s).unwrap_or_else(|_| "[]".into()))
            .unwrap_or_else(|| "[]".into());
        let requested_flag = if requested_scopes.is_some() { 1 } else { 0 };
        let mut stmt = conn
            .prepare(
                "UPDATE auth_pairing_links
                 SET consumed_at = ?1
                 WHERE credential = ?2
                   AND revoked_at IS NULL
                   AND consumed_at IS NULL
                   AND expires_at > ?1
                   AND (
                     subject NOT LIKE 'mcp-approval:%'
                     OR subject = ?3
                   )
                   AND (
                     proof_key_thumbprint IS NULL
                     OR proof_key_thumbprint = ?4
                   )
                   AND (
                     requires_connect_approval = 0
                     OR proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices)
                   )
                   AND (?5 = 0 OR EXISTS (
                     SELECT 1 FROM json_each(?6) AS requested
                     WHERE requested.value IN (SELECT value FROM json_each(auth_pairing_links.scopes))
                   ))
                   AND NOT EXISTS (
                     SELECT 1 FROM json_each(?7) AS required
                     WHERE required.value NOT IN (SELECT value FROM json_each(auth_pairing_links.scopes))
                   )
                 RETURNING id, credential, method, scopes, subject, label, created_at, expires_at,
                           proof_key_thumbprint, requires_connect_approval, requested_client_json",
            )
            .map_err(|e| e.to_string())?;
        let row = stmt
            .query_row(
                params![
                    now,
                    credential,
                    allowed_subject,
                    proof_key_thumbprint,
                    requested_flag,
                    requested_json,
                    required_json,
                ],
                pairing_link_from_row,
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(row)
    }

    pub fn pairing_link_by_credential(&self, credential: &str) -> Result<Option<PairingLinkStatus>, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, credential, method, scopes, subject, label, created_at, expires_at,
                    proof_key_thumbprint, requires_connect_approval, requested_client_json,
                    consumed_at, revoked_at,
                    EXISTS (
                      SELECT 1 FROM auth_connect_devices
                      WHERE auth_connect_devices.proof_key_thumbprint = auth_pairing_links.proof_key_thumbprint
                    )
             FROM auth_pairing_links WHERE credential = ?1",
            params![credential],
            |r| {
                Ok(PairingLinkStatus {
                    link: pairing_link_from_row(r)?,
                    consumed_at: r.get(11)?,
                    revoked_at: r.get(12)?,
                    connect_approved: r.get::<_, i64>(13)? != 0,
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn revoke_pairing_link(&self, id: &str, revoked_at: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_pairing_links SET revoked_at = ?2
             WHERE id = ?1 AND revoked_at IS NULL AND consumed_at IS NULL",
            params![id, revoked_at],
        )
        .map(|n| n > 0)
        .map_err(|e| e.to_string())
    }

    pub fn record_connect_request_client(&self, pairing_link_id: &str, client_json: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_pairing_links SET requested_client_json = ?2 WHERE id = ?1",
            params![pairing_link_id, client_json],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn approve_connect_request(&self, pairing_link_id: &str, approved_at: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let thumb: Option<String> = conn
            .query_row(
                "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
                 SELECT proof_key_thumbprint, requested_client_json, ?2
                 FROM auth_pairing_links
                 WHERE id = ?1
                   AND requires_connect_approval = 1
                   AND proof_key_thumbprint IS NOT NULL
                   AND revoked_at IS NULL
                   AND consumed_at IS NULL
                   AND expires_at > ?2
                 ON CONFLICT (proof_key_thumbprint) DO UPDATE
                   SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)
                 RETURNING proof_key_thumbprint",
                params![pairing_link_id, approved_at],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(thumb.is_some())
    }

    pub fn trust_connect_device(
        &self,
        proof_key_thumbprint: &str,
        client_json: Option<&str>,
        approved_at: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (proof_key_thumbprint) DO UPDATE
               SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)",
            params![proof_key_thumbprint, client_json, approved_at],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn is_connect_device_trusted(&self, proof_key_thumbprint: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT 1 FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
            params![proof_key_thumbprint],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    pub fn find_pending_connect(&self, proof_key_thumbprint: &str, now: &str) -> Option<(String, String)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, credential FROM auth_pairing_links
             WHERE proof_key_thumbprint = ?1
               AND requires_connect_approval = 1
               AND revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?2
             ORDER BY created_at DESC LIMIT 1",
            params![proof_key_thumbprint, now],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn revoke_connect_device(&self, proof_key_thumbprint: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
            params![proof_key_thumbprint],
        )
        .map(|n| n > 0)
        .map_err(|e| e.to_string())
    }

    pub fn revoke_connect_devices_except(&self, keep: Option<&str>) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        match keep {
            Some(keep) => conn.execute(
                "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint <> ?1",
                params![keep],
            ),
            None => conn.execute("DELETE FROM auth_connect_devices", []),
        }
        .map_err(|e| e.to_string())
    }

    pub fn revoke_unspent_links_by_proof_key(
        &self,
        proof_key_thumbprint: Option<&str>,
        keep_proof_key_thumbprint: Option<&str>,
        include_unbound: bool,
        revoked_at: &str,
    ) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_pairing_links
             SET revoked_at = ?1
             WHERE revoked_at IS NULL
               AND consumed_at IS NULL
               AND (
                 (
                   proof_key_thumbprint IS NOT NULL
                   AND (?2 IS NULL OR proof_key_thumbprint = ?2)
                   AND proof_key_thumbprint IS NOT ?3
                 )
                 OR (proof_key_thumbprint IS NULL AND ?4 = 1)
               )",
            params![
                revoked_at,
                proof_key_thumbprint,
                keep_proof_key_thumbprint,
                if include_unbound { 1 } else { 0 },
            ],
        )
        .map_err(|e| e.to_string())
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
