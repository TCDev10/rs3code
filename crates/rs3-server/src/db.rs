#[path = "providers/claude/projection.rs"]
mod claude_projection;
pub(crate) use claude_projection::ClaudeRun;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = include_str!("../assets/schema.sql");

pub struct Database {
    pub(crate) conn: Mutex<Connection>,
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
            || std::fs::metadata(&path)
                .map(|m| m.len() == 0)
                .unwrap_or(true);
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

    /// Runs `f` with the SQLite connection. Used by feature modules that own their tables.
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let conn = self.conn.lock().unwrap();
        f(&conn)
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

    pub fn revoke_sessions_except(
        &self,
        session_id: &str,
        revoked_at: &str,
    ) -> Result<usize, String> {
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

    pub fn pairing_link_by_credential(
        &self,
        credential: &str,
    ) -> Result<Option<PairingLinkStatus>, String> {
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

    pub fn record_connect_request_client(
        &self,
        pairing_link_id: &str,
        client_json: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE auth_pairing_links SET requested_client_json = ?2 WHERE id = ?1",
            params![pairing_link_id, client_json],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn approve_connect_request(
        &self,
        pairing_link_id: &str,
        approved_at: &str,
    ) -> Result<bool, String> {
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

    pub fn find_pending_connect(
        &self,
        proof_key_thumbprint: &str,
        now: &str,
    ) -> Option<(String, String)> {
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
                s.and_then(|v| serde_json::from_str(&v).ok())
                    .unwrap_or(Value::Null)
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
        self.thread_shells(archived, None)
    }

    fn thread_shells(&self, archived: bool, thread_id: Option<&str>) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let archive = if archived { "IS NOT NULL" } else { "IS NULL" };
        let single = if thread_id.is_some() {
            "AND thread_id=?1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT thread_id, payload_json FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND archived_at {archive} {single}
             ORDER BY updated_at DESC, thread_id ASC"
        );
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let params: Vec<_> = thread_id.into_iter().collect();
        let rows: Vec<(String, String)> = match stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok((row.get(0)?, row.get(1)?))
            }) {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => return out,
        };
        drop(stmt);
        for (thread_id, payload) in rows {
            let Ok(mut v) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            if v.get("id").is_none() {
                continue;
            }
            let latest: Option<(String, String, Option<String>, String)> = conn
                .query_row(
                    "SELECT run_id, status, completed_at, requested_at FROM orchestration_v2_projection_runs
                     WHERE thread_id = ?1 AND status != 'rolled_back' ORDER BY ordinal DESC LIMIT 1",
                    params![thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .ok()
                .flatten();
            let activity: Option<(String, String)> = conn.query_row(
                "SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1
                    AND status IN ('preparing','starting','running','waiting') ORDER BY ordinal DESC LIMIT 1",
                params![thread_id], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional().ok().flatten();
            let item_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items WHERE thread_id=?1
                 AND (run_id IS NULL OR run_id NOT IN (SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='rolled_back'))",
                params![thread_id], |r| r.get(0),
            ).unwrap_or(0);
            let latest_message: Option<Value> = conn.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1
                 AND role IN ('user','assistant') AND (run_id IS NULL OR run_id NOT IN (
                 SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='rolled_back'))
                 ORDER BY updated_at DESC, message_id DESC LIMIT 1",
                params![thread_id], |r| r.get::<_,String>(0),
            ).optional().ok().flatten().and_then(|raw| serde_json::from_str(&raw).ok());
            let latest_user: Option<String> = conn.query_row(
                "SELECT MAX(created_at) FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND role='user'
                 AND (run_id IS NULL OR run_id NOT IN (
                 SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='rolled_back'))",
                params![thread_id], |r| r.get(0),
            ).ok().flatten();
            let runtime: Option<Value> = conn
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id=?1 AND status='pending' ORDER BY created_at ASC LIMIT 1",
                    params![thread_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str(&raw).ok());
            let has_plan: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_plans WHERE thread_id=?1 AND kind='proposed_plan' AND status='active')",
                params![thread_id], |r| r.get(0),
            ).unwrap_or(false);
            let Some(obj) = v.as_object_mut() else {
                continue;
            };
            let (run_id, status, completed, requested) = latest
                .as_ref()
                .map(|(id, status, completed, requested)| {
                    (
                        Some(id),
                        status.as_str(),
                        completed.as_ref(),
                        Some(requested),
                    )
                })
                .unwrap_or((None, "idle", None, None));
            obj.insert("latestRunId".into(), json!(run_id));
            obj.insert(
                "status".into(),
                json!(activity
                    .as_ref()
                    .map(|(_, status)| status.as_str())
                    .unwrap_or(status)),
            );
            obj.insert(
                "activeRunId".into(),
                json!(activity.as_ref().map(|(id, _)| id)),
            );
            obj.insert(
                "activityRunStatus".into(),
                json!(activity.as_ref().map(|(_, status)| status)),
            );
            obj.insert("latestRunRequestedAt".into(), json!(requested));
            obj.insert("latestRunCompletedAt".into(), json!(completed));
            obj.insert(
                "pendingRuntimeRequest".into(),
                json!(runtime.map(|request| json!({
                    "id":request["id"], "kind":request["kind"], "createdAt":request["createdAt"],
                    "blocking":request["responseCapability"]["type"] == "live",
                }))),
            );
            obj.insert("latestVisibleMessage".into(), json!(latest_message.map(|message| json!({
                "id":message["id"], "role":message["role"], "updatedAt":message["updatedAt"],
                "text":message["text"].as_str().unwrap_or_default().chars().take(240).collect::<String>(),
            }))));
            obj.insert("latestUserMessageAt".into(), json!(latest_user));
            obj.insert("hasActionableProposedPlan".into(), json!(has_plan));
            obj.insert("itemCount".into(), json!(item_count));
            obj.insert("visibleItemCount".into(), json!(item_count));
            for key in [
                "branch",
                "worktreePath",
                "forkedFrom",
                "activeProviderThreadId",
                "archivedAt",
                "settledOverride",
                "settledAt",
                "deletedAt",
            ] {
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
        self.projects()
            .into_iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(project_id))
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
        let command_id = m
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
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
                let title = m
                    .get("title")
                    .and_then(Value::as_str)
                    .ok_or("title is required")?;
                let root = m
                    .get("workspaceRoot")
                    .and_then(Value::as_str)
                    .ok_or("workspaceRoot is required")?;
                if m.get("createWorkspaceRootIfMissing")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    let _ = std::fs::create_dir_all(root);
                }
                let scripts = m.get("scripts").cloned().unwrap_or_else(|| json!([]));
                let tracked = m
                    .get("trackedFolders")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let model = m
                    .get("defaultModelSelection")
                    .filter(|v| !v.is_null())
                    .map(|v| v.to_string());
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
                let seq = Self::append_project_event(
                    &conn,
                    &project_id,
                    "project.created",
                    &command_id,
                    now,
                    &payload,
                )
                .map_err(err)?;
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
                    let sv = if v.is_null() {
                        None
                    } else {
                        Some(v.to_string())
                    };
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
                    let sv = if v.is_null() {
                        None
                    } else {
                        Some(v.to_string())
                    };
                    conn.execute(
                        "UPDATE projection_projects SET project_icon_json = ?2, updated_at = ?3 WHERE project_id = ?1",
                        params![project_id, sv, now],
                    ).map_err(err)?;
                }
                let seq = Self::append_project_event(
                    &conn,
                    &project_id,
                    "project.meta-updated",
                    &command_id,
                    now,
                    m,
                )
                .map_err(err)?;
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
                let seq = Self::append_project_event(
                    &conn,
                    &project_id,
                    "project.deleted",
                    &command_id,
                    now,
                    &payload,
                )
                .map_err(err)?;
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

    pub fn turn_item(&self, thread: &str, item: &str) -> Result<Option<Value>, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread, item],
            |row| row.get::<_, String>(0),
        ).optional().map_err(|error| error.to_string())?
            .map(|raw| serde_json::from_str(&raw).map_err(|error| error.to_string()))
            .transpose()
    }

    pub fn thread_worktrees(&self) -> Vec<(String, String)> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut statement) = conn.prepare(
            "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND json_type(payload_json, '$.worktreePath')='text'
             ORDER BY thread_id",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// Full thread projection assembled from the stored payload rows.
    pub fn thread_projection(&self, thread_id: &str) -> Option<Value> {
        self.thread_projection_window(thread_id, None)
    }

    /// Recent turn items only, for bounded and history pages.
    pub fn thread_projection_window(
        &self,
        thread_id: &str,
        recent: Option<usize>,
    ) -> Option<Value> {
        let thread = self.thread_payload(thread_id)?;
        let conn = self.conn.lock().unwrap();
        let rows = |table: &str, order: &str| {
            Self::payload_rows(
                &conn,
                &format!("SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id = ?1 {order}"),
                thread_id,
            )
        };
        let turn_items = if let Some(limit) = recent {
            let mut items = Self::payload_rows(
                &conn,
                &format!(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1
                     AND (run_id IS NULL OR run_id NOT IN (SELECT run_id FROM orchestration_v2_projection_runs WHERE status = 'rolled_back' AND thread_id = ?1))
                     ORDER BY ordinal DESC LIMIT {limit}"
                ),
                thread_id,
            );
            items.reverse();
            items
        } else {
            rows("turn_items", "AND (run_id IS NULL OR run_id NOT IN (SELECT run_id FROM orchestration_v2_projection_runs WHERE status = 'rolled_back' AND thread_id = ?1)) ORDER BY ordinal ASC")
        };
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
        let mut transfers = Self::payload_rows(
            &conn,
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers WHERE target_thread_id = ?1 ORDER BY updated_at ASC, context_transfer_id ASC",
            thread_id,
        );
        let mut inherited = Vec::new();
        for transfer in &mut transfers {
            if let Some(rows) = transfer
                .as_object_mut()
                .and_then(|object| object.remove("rs3InheritedTurnItems"))
            {
                if transfer["type"] == "fork" {
                    inherited = rows.as_array().cloned().unwrap_or_default();
                }
            }
        }
        let offset = inherited
            .last()
            .and_then(|row| row["position"].as_u64())
            .map_or(0, |p| p + 1);
        for row in &mut visible {
            row["position"] = json!(row["position"].as_u64().unwrap_or(0) + offset);
        }
        visible.sort_by_key(|v| v.get("position").and_then(Value::as_u64).unwrap_or(0));
        inherited.extend(visible);
        // Forks of forks inherit the ancestor forks' marker rows, which the stored snapshot
        // does not keep. Rebuild them from the lineage, as the TS visible timeline nests them.
        if thread["forkedFrom"]["type"] == "run" && thread["lineage"]["sideChat"] != true {
            let insert_marker = |rows: &mut Vec<Value>, at: usize, marker: Value| {
                let position = if at > 0 {
                    rows[at - 1]["position"].as_u64().unwrap_or(0) + 1
                } else {
                    0
                };
                for row in rows.iter_mut().skip(at) {
                    row["position"] = json!(row["position"].as_u64().unwrap_or(0) + 1);
                }
                let mut marker = marker;
                marker["position"] = json!(position);
                rows.insert(at, marker);
            };
            let mut end = inherited
                .iter()
                .position(|row| row["visibility"] == "local")
                .unwrap_or(inherited.len());
            let mut source_id = thread["forkedFrom"]["threadId"].as_str().map(str::to_owned);
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = source_id {
                if !seen.insert(id.clone()) {
                    break;
                }
                let payload: Option<Value> = conn
                    .query_row(
                        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                        params![id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .and_then(|raw| serde_json::from_str(&raw).ok());
                let Some(source_thread) = payload else {
                    return None;
                };
                if source_thread["forkedFrom"]["type"] != "run"
                    || source_thread["lineage"]["sideChat"] == true
                {
                    break;
                }
                let parent = source_thread["forkedFrom"]["threadId"].clone();
                let created = source_thread["createdAt"].clone();
                let marker_id = format!("turn-item:fork:{id}");
                let marker = json!({
                    "visibility": "inherited",
                    "sourceThreadId": parent,
                    "sourceItemId": marker_id,
                    "item": {
                        "id": marker_id,
                        "threadId": id,
                        "runId": null,
                        "nodeId": null,
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 0,
                        "status": "completed",
                        "title": "Forked from conversation",
                        "startedAt": null,
                        "completedAt": created,
                        "updatedAt": created,
                        "type": "fork",
                        "source": {"type": "run", "threadId": parent, "runId": source_thread["forkedFrom"]["runId"]},
                        "targetThreadId": id,
                    },
                });
                let at = inherited[..end]
                    .iter()
                    .position(|row| row["sourceThreadId"] == id.as_str())
                    .unwrap_or(end);
                // Forks taken after the marker existed already carry it in the snapshot.
                let present = inherited[..end]
                    .iter()
                    .any(|row| row["item"]["id"] == marker_id.as_str());
                if !present {
                    insert_marker(&mut inherited, at, marker);
                }
                end = at;
                source_id = parent.as_str().map(str::to_owned);
            }
        }
        // A run fork shows a synthetic "Forked from conversation" row between the rows it
        // inherits and its own, as the TS visible timeline builds it.
        if thread["forkedFrom"]["type"] == "run" && thread["lineage"]["sideChat"] != true {
            let source = thread["forkedFrom"]["threadId"].clone();
            let created = thread["createdAt"].clone();
            let marker_id = format!("turn-item:fork:{thread_id}");
            let marker = json!({
                "visibility": "synthetic",
                "sourceThreadId": source,
                "sourceItemId": marker_id,
                "item": {
                    "id": marker_id,
                    "threadId": thread_id,
                    "runId": null,
                    "nodeId": null,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": "Forked from conversation",
                    "startedAt": null,
                    "completedAt": created,
                    "updatedAt": created,
                    "type": "fork",
                    "source": {"type": "run", "threadId": source, "runId": thread["forkedFrom"]["runId"]},
                    "targetThreadId": thread_id,
                },
            });
            let at = inherited
                .iter()
                .position(|row| row["visibility"] == "local")
                .unwrap_or(inherited.len());
            let position = if at > 0 {
                inherited[at - 1]["position"].as_u64().unwrap_or(0) + 1
            } else {
                0
            };
            for row in inherited.iter_mut().skip(at) {
                row["position"] = json!(row["position"].as_u64().unwrap_or(0) + 1);
            }
            let mut marker = marker;
            marker["position"] = json!(position);
            inherited.insert(at, marker);
        }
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
            "providerSessions": Self::payload_rows(&conn,
                "SELECT payload_json FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id IN
                (SELECT provider_session_id FROM orchestration_v2_projection_provider_session_bindings WHERE thread_id=?1)",
                thread_id),
            "providerThreads": rows("provider_threads", ""),
            "providerTurns": rows("provider_turns", "ORDER BY ordinal ASC"),
            "runtimeRequests": rows("runtime_requests", ""),
            "messages": rows("messages", "AND (run_id IS NULL OR run_id NOT IN (SELECT run_id FROM orchestration_v2_projection_runs WHERE status = 'rolled_back' AND thread_id = ?1)) ORDER BY created_at ASC"),
            "plans": rows("plans", ""),
            "turnItems": turn_items,
            "checkpointScopes": rows("checkpoint_scopes", ""),
            "checkpoints": rows("checkpoints", ""),
            "contextHandoffs": rows("context_handoffs", ""),
            "contextTransfers": transfers,
            "visibleTurnItems": inherited,
            "updatedAt": updated_at,
        }))
    }

    /// Shell of one thread (same shape as the shell snapshot entries).
    pub fn thread_shell(&self, thread_id: &str) -> Option<Value> {
        [false, true]
            .into_iter()
            .find_map(|archived| self.thread_shells(archived, Some(thread_id)).pop())
    }

    pub(crate) fn next_turn_ordinal(conn: &Connection, thread_id: &str) -> i64 {
        conn.query_row(
            "SELECT COALESCE(MAX(ordinal), 1000000) + 1 FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(1_000_001)
    }

    pub(crate) fn append_thread_event(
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

    pub(crate) fn insert_thread(
        conn: &Connection,
        thread: &Value,
        id: &str,
        now: &str,
    ) -> Result<(), String> {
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
        Ok(())
    }

    /// Creates a thread row (app-thread payload) and returns the event sequence.
    #[cfg(test)]
    pub fn create_thread(
        &self,
        thread: &Value,
        command_id: &str,
        now: &str,
    ) -> Result<i64, String> {
        self.create_launched_thread(thread, command_id, now, None)
    }

    pub(crate) fn create_launched_thread(
        &self,
        thread: &Value,
        command_id: &str,
        now: &str,
        initial: Option<&Value>,
    ) -> Result<i64, String> {
        let id = thread
            .get("id")
            .and_then(Value::as_str)
            .ok_or("thread id missing")?;
        let mut conn = self.conn.lock().unwrap();
        let conn = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if let Some(sequence) =
            crate::orchestration_commands::lookup_receipt(&conn, command_id, "thread.create", id)?
        {
            return Ok(sequence);
        }
        Self::insert_thread(&conn, thread, id, now)?;
        let sequence =
            Self::append_thread_event(&conn, id, "thread.created", command_id, now, thread)
                .map_err(|error| error.to_string())?;
        crate::orchestration_commands::receipt(
            &conn,
            command_id,
            "thread.create",
            id,
            now,
            sequence,
        )?;
        let sequence = if let Some(initial) = initial {
            let message = crate::orchestration::required(initial, "messageId")?;
            let command = crate::orchestration::required(initial, "commandId")?;
            let status = if initial["dispatchMode"]["type"] == "defer_start" {
                "preparing"
            } else {
                "queued"
            };
            let (sequence, _) =
                Self::insert_user_turn(&conn, thread, id, message, initial, command, status, now)?;
            // The carried first message is part of thread.create, so its events name the
            // launch command, as TypeScript does. The separate receipt stays under the
            // message command id: command_id is the receipt primary key, and the launch
            // command already owns the thread.create receipt. Replay looks that suffix up.
            if command != command_id {
                conn.execute(
                    "UPDATE orchestration_events SET command_id = ?2, correlation_id = ?2 WHERE stream_id = ?1 AND command_id = ?3",
                    rusqlite::params![id, command_id, command],
                )
                .map_err(|error| error.to_string())?;
            }
            crate::orchestration_commands::receipt(
                &conn,
                command,
                "message.dispatch",
                id,
                now,
                sequence,
            )?;
            sequence
        } else {
            sequence
        };
        conn.commit().map_err(|error| error.to_string())?;
        Ok(sequence)
    }

    /// Stores a user message plus its turn item and a queued run. Returns (sequence, run ordinal).
    pub fn add_user_message(
        &self,
        thread_id: &str,
        message_id: &str,
        input: &Value,
        command_id: &str,
        status: &str,
        now: &str,
    ) -> Result<(i64, String), String> {
        let thread = self.thread_payload(thread_id).ok_or("Thread not found")?;
        let mut connection = self.conn.lock().unwrap();
        let conn = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let (seq, run) = Self::insert_user_turn(
            &conn, &thread, thread_id, message_id, input, command_id, status, now,
        )?;
        crate::orchestration_commands::receipt(
            &conn,
            command_id,
            "message.dispatch",
            thread_id,
            now,
            seq,
        )?;
        conn.commit().map_err(|error| error.to_string())?;
        Ok((seq, run))
    }

    pub(crate) fn insert_user_turn(
        conn: &Connection,
        thread: &Value,
        thread_id: &str,
        message_id: &str,
        input: &Value,
        command_id: &str,
        status: &str,
        now: &str,
    ) -> Result<(i64, String), String> {
        let text = input["text"].as_str().ok_or("text is required")?;
        let attachments = input["attachments"].as_array().cloned().unwrap_or_default();
        let started_at = (status == "running").then_some(now);
        let model_selection = input
            .get("modelSelection")
            .or_else(|| thread.get("modelSelection"))
            .cloned()
            .unwrap_or_else(|| json!({ "instanceId": "codex", "model": "gpt-6-luna" }));
        let provider_instance = model_selection
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .to_string();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE message_id = ?1)",
            [message_id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if exists {
            return Err("Message ID already in use".into());
        }
        let ordinal: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(1);
        let run_id = format!("run:thread:{thread_id}:ordinal:{ordinal}");
        let root_node = format!("node:run:run%3Athread%3A{thread_id}%3Aordinal%3A{ordinal}:root");
        let actor = input["createdBy"].as_str().unwrap_or("user");
        let mut message = json!({
            "createdBy":actor, "creationSource":input["creationSource"].as_str().unwrap_or("web"), "id":message_id, "threadId": thread_id,
            "runId": run_id, "nodeId": root_node, "role": "user", "text": text, "attachments": attachments,
            "streaming": false, "createdAt": now, "updatedAt": now,
        });
        for field in [
            "context",
            "notification",
            "delegatedCompletion",
            "scheduledTaskId",
            "senderThreadId",
            "outputSchema",
        ] {
            if let Some(value) = input.get(field) {
                message[field] = value.clone();
            }
        }
        crate::orchestration_guest::transition(
            conn,
            thread_id,
            &message["context"]["guest"],
            true,
            now,
            command_id,
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, 'user', 0, ?5, ?5, ?6)",
            params![message_id, thread_id, run_id, root_node, now, message.to_string()],
        ).map_err(|e| e.to_string())?;
        let item_ordinal = Self::next_turn_ordinal(&conn, thread_id);
        let mut item = json!({
            "id": format!("turn-item:message:{message_id}"), "threadId": thread_id, "runId": run_id, "nodeId": root_node,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": item_ordinal, "status": "completed", "title": null, "startedAt": now, "completedAt": now, "updatedAt": now,
            "createdBy":actor, "creationSource":input["creationSource"].as_str().unwrap_or("web"), "type":"user_message", "messageId": message_id,
            "inputIntent": "turn_start", "text": text, "attachments": attachments,
        });
        let notification = crate::orchestration_delivery::notification(&message);
        if let Some(notification) = notification.as_object() {
            item["type"] = json!("notification");
            item["status"] = json!("pending");
            item["completedAt"] = Value::Null;
            let fields = item.as_object_mut().unwrap();
            for key in ["text", "inputIntent", "attachments"] {
                fields.remove(key);
            }
            fields.extend(notification.clone());
        }
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, ?8, ?9, ?6, ?7)",
            params![format!("turn-item:message:{message_id}"), thread_id, run_id, root_node, item_ordinal, now, item.to_string(), item["type"].as_str(), item["status"].as_str()],
        ).map_err(|e| e.to_string())?;
        let restarting = status == "queued" && input["dispatchMode"]["type"] == "restart_active";
        if restarting {
            conn.execute(
                "UPDATE orchestration_v2_projection_runs
                    SET payload_json=json_set(payload_json,'$.queuePosition',MAX(1,COALESCE(json_extract(payload_json,'$.queuePosition'),ordinal))+1)
                  WHERE thread_id=?1 AND status='queued'",[thread_id],
            ).map_err(|error| error.to_string())?;
            crate::orchestration_runs::set_hold(conn, thread_id, false)
                .map_err(|error| error.to_string())?;
        }
        let position = if restarting {
            Some(1)
        } else if status == "queued" {
            Some(conn.query_row(
                "SELECT COALESCE(MAX(COALESCE(json_extract(payload_json,'$.queuePosition'),ordinal)),0)+1
                 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='queued'",
                [thread_id], |row| row.get::<_,i64>(0),
            ).map_err(|error| error.to_string())?)
        } else {
            None
        };
        let mut run = json!({
            "id": run_id, "threadId": thread_id, "ordinal": ordinal, "providerInstanceId": provider_instance,
            "modelSelection": model_selection, "providerThreadId": null, "activeAttemptId": null,
            "userMessageId": message_id, "rootNodeId": root_node, "status": status, "queuePosition": position,
            "requestedAt": now, "startedAt": started_at, "freshContext": input["freshContext"] == true, "rs3WorkspaceStrategy":input["dispatchMode"]["workspaceStrategy"], "completedAt": null, "checkpointId": null, "contextHandoffId": null,
        });
        if status == "queued" && input.get("modelSelection").is_none() {
            run["rs3FollowsThreadSelection"] = json!(true);
            message["followsThreadSelection"] = json!(true);
            conn.execute("UPDATE orchestration_v2_projection_messages SET payload_json=?2 WHERE message_id=?1",
                params![message_id,message.to_string()]).map_err(|error| error.to_string())?;
        }
        if status == "preparing" && input["dispatchMode"]["workspaceStrategy"].is_object() {
            run["workspacePreparation"] = input["dispatchMode"]["workspaceStrategy"].clone();
        }
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id)
             VALUES (?1, ?2, ?3, ?7, ?4, ?5, ?6, ?7)",
            params![run_id, thread_id, ordinal, status, now, run.to_string(), provider_instance],
        ).map_err(|e| e.to_string())?;
        let node = json!({
            "id": root_node, "threadId": thread_id, "runId": run_id, "parentNodeId": null, "rootNodeId": root_node,
            "kind": "root_turn", "status": if status == "running" { "running" } else { "pending" }, "countsForRun": true, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": started_at, "completedAt": null,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_nodes (node_id, thread_id, run_id, parent_node_id, root_node_id, kind, status, started_at, payload_json) VALUES (?1, ?2, ?3, NULL, ?1, 'root_turn', ?4, ?5, ?6)",
            params![root_node, thread_id, run_id, node["status"].as_str(), started_at, node.to_string()],
        ).map_err(|error| error.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
            params![thread_id, format!("turn-item:message:{message_id}"), item_ordinal],
        ).map_err(|error| error.to_string())?;
        conn.execute(
            "UPDATE orchestration_v2_projection_threads SET updated_at=?2,
                 payload_json=json_set(payload_json,'$.updatedAt',?2) WHERE thread_id=?1",
            params![thread_id, now],
        )
        .map_err(|error| error.to_string())?;
        let seq = Self::append_thread_event(
            conn,
            thread_id,
            "message.updated",
            command_id,
            now,
            &message,
        )
        .map_err(|e| e.to_string())?;
        let seq = if item["type"] == "notification" {
            Self::append_thread_event(conn, thread_id, "turn-item.updated", command_id, now, &item)
                .map_err(|error| error.to_string())?
        } else {
            seq
        };
        let seq = if status == "preparing" {
            crate::orchestration_prepare::item(conn, &run, "running", None, now, command_id)?
        } else {
            seq
        };
        Ok((seq, run_id))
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
        let mut connection = self.conn.lock().unwrap();
        let conn = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let active: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND run_id = ?2 AND status IN ('starting','running','waiting'))",
            params![thread_id, run_id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if !active {
            return crate::orchestration_commands::sequence(&conn)
                .map_err(|error| error.to_string());
        }
        let streamed = conn.query_row(
            "SELECT message_id,created_at FROM orchestration_v2_projection_messages WHERE message_id=?1 AND thread_id=?2 AND run_id=?3",
            params![format!("message:rs3:{run_id}:provider"), thread_id, run_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ).optional().map_err(|error| error.to_string())?;
        let (message_id, created_at) = streamed.clone().unwrap_or_else(|| {
            (
                format!("message:rs3:{}", uuid::Uuid::new_v4()),
                now.to_owned(),
            )
        });
        let item_id = if streamed.is_some() {
            format!("turn-item:rs3:{run_id}:provider:answer")
        } else {
            format!("turn-item:message:{message_id}")
        };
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
            "streaming": false, "createdAt": created_at, "updatedAt": now,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, 'assistant', 0, ?5, ?6, ?7)",
            params![message_id, thread_id, run_id, root_node, created_at, now, message.to_string()],
        ).map_err(|e| e.to_string())?;
        let item_ordinal = conn.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![thread_id, item_id], |r| r.get::<_, i64>(0),
        ).optional().map_err(|error| error.to_string())?
            .unwrap_or_else(|| Self::next_turn_ordinal(&conn, thread_id));
        let item = json!({
            "id": item_id, "threadId": thread_id, "runId": run_id, "nodeId": root_node,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": item_ordinal, "status": "completed", "title": null, "startedAt": created_at, "completedAt": now, "updatedAt": now,
            "type": "assistant_message", "phase": "final_answer", "messageId": message_id, "text": text, "streaming": false,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, 'assistant_message', 'completed', ?6, ?7)",
            params![item_id, thread_id, run_id, root_node, item_ordinal, now, item.to_string()],
        ).map_err(|e| e.to_string())?;
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
            params![thread_id, item_id, item_ordinal],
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
                "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1 AND run_id = ?2",
                params![thread_id, run_id],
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
        let sequence =
            Self::append_thread_event(&conn, thread_id, "message.updated", "", now, &message)
                .map_err(|error| error.to_string())?;
        conn.commit().map_err(|error| error.to_string())?;
        Ok(sequence)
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

    pub fn provider_history(
        &self,
        thread: &str,
        instance: &str,
        cwd: &str,
    ) -> Option<(String, u64)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT json_extract(payload_json,'$.rs3NativeThreadId'),ordinal
             FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND provider_instance_id=?2
                AND status IN ('completed','interrupted') AND json_extract(payload_json,'$.rs3NativeCwd')=?3
                AND json_type(payload_json,'$.rs3NativeThreadId')='text'
                AND json_extract(payload_json,'$.rs3NativeRetired') IS NOT 1
             ORDER BY ordinal DESC LIMIT 1",
            params![thread,instance,cwd],|row|Ok((row.get(0)?,row.get(1)?)),
        ).optional().ok().flatten()
    }

    pub fn remember_native_thread(&self, thread_id: &str, native: &str) {
        let conn = self.conn.lock().unwrap();
        let native_ref = format!("rs3-native:{native}");
        let _ = conn.execute(
            "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?2, payload_json=json_set(payload_json,'$.activeProviderThreadId',?2) WHERE thread_id=?1",
            params![thread_id, native_ref],
        );
    }

    pub fn set_native_thread_id(&self, thread_id: &str, run: &str, native: &str, cwd: &str) {
        let mut conn = self.conn.lock().unwrap();
        let Ok(tx) = conn.transaction() else {
            return;
        };
        if tx
            .execute(
                "UPDATE orchestration_v2_projection_runs
             SET payload_json=json_set(payload_json,'$.rs3NativeThreadId',?3,'$.rs3NativeCwd',?4)
             WHERE thread_id=?1 AND run_id=?2 AND status IN ('starting','running','waiting')",
                params![thread_id, run, native, cwd],
            )
            .is_err()
        {
            return;
        }
        if tx.execute(
            "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?3
             WHERE thread_id=?1 AND EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
                WHERE r.run_id=?2 AND r.thread_id=?1 AND r.status IN ('starting','running','waiting')
                  AND r.provider_instance_id=orchestration_v2_projection_threads.provider_instance_id)",
            params![thread_id,run,format!("rs3-native:{native}")],
        ).is_ok() { let _=tx.commit(); }
    }

    /// Incoming Claude driver helper: stores a user message and run in the Claude queue format.
    pub fn add_claude_user_message(
        &self,
        thread_id: &str,
        message_id: &str,
        text: &str,
        command_id: &str,
        now: &str,
        driver: &str,
        selection: Option<&Value>,
        attachments: Option<&Value>,
        queue_position: Option<usize>,
    ) -> Result<(i64, i64, String), String> {
        let thread = self.thread_payload(thread_id).unwrap_or(Value::Null);
        let model_selection = selection
            .or_else(|| thread.get("modelSelection"))
            .cloned()
            .unwrap_or_else(|| json!({ "instanceId": "codex", "model": "gpt-6-luna" }));
        let provider_instance = selection
            .and_then(|m| m.get("instanceId"))
            .or_else(|| thread.get("providerInstanceId"))
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .to_string();
        let mut lock = self.conn.lock().unwrap();
        let conn = lock.transaction().map_err(|e| e.to_string())?;
        let attachments = attachments.cloned().unwrap_or_else(|| json!([]));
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
            "runId": run_id, "nodeId": root_node, "role": "user", "text": text, "attachments": attachments,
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
            "inputIntent": if queue_position.is_some() {"queued_turn"} else {"turn_start"}, "text": text, "attachments": attachments,
        });
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, 'user_message', 'completed', ?6, ?7)",
            params![format!("turn-item:message:{message_id}"), thread_id, run_id, root_node, item_ordinal, now, item.to_string()],
        ).map_err(|e| e.to_string())?;
        let run_status = if queue_position.is_some() {
            "queued"
        } else {
            "running"
        };
        let started_at = queue_position.is_none().then_some(now);
        let mut run = json!({
            "id": run_id, "threadId": thread_id, "ordinal": ordinal, "providerInstanceId": provider_instance,
            "modelSelection": model_selection, "providerThreadId": null, "activeAttemptId": null,
            "userMessageId": message_id, "rootNodeId": root_node, "status": run_status, "queuePosition": queue_position,
            "requestedAt": now, "startedAt": started_at, "completedAt": null, "checkpointId": null, "contextHandoffId": null,
        });
        if driver == "claudeAgent" {
            run["rs3ClaudeRun"] = json!(true);
        }
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id) VALUES (?1, ?2, ?3, ?6, ?8, ?4, ?5, ?7)",
            params![run_id, thread_id, ordinal, now, run.to_string(), driver, provider_instance, run_status],
        ).map_err(|e| e.to_string())?;
        let node = json!({
            "id": root_node, "threadId": thread_id, "runId": run_id, "parentNodeId": null, "rootNodeId": root_node,
            "kind": "root_turn", "status": if queue_position.is_some() {"pending"} else {"running"}, "countsForRun": true, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": started_at, "completedAt": null,
        });
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_nodes (node_id, thread_id, run_id, parent_node_id, root_node_id, kind, status, started_at, payload_json) VALUES (?1, ?2, ?3, NULL, ?1, 'root_turn', ?6, ?4, ?5)",
            params![root_node, thread_id, run_id, started_at, node.to_string(), node["status"].as_str()],
        );
        let _ = conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
            params![thread_id, format!("turn-item:message:{message_id}"), item_ordinal],
        );
        let seq = Self::append_thread_event(
            &conn,
            thread_id,
            "message.updated",
            command_id,
            now,
            &message,
        )
        .map_err(|e| e.to_string())?;
        conn.commit().map_err(|e| e.to_string())?;
        Ok((seq, ordinal, run_id))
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
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap_or(0);
        let page_count: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap_or(0);
        let free: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);
        let auto: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap_or(0);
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
        raw.map(|s| parse_scopes(&s).iter().any(|item| item == scope))
            .unwrap_or(false)
    }

    pub fn deleted_checkpoint_targets(
        &self,
    ) -> Vec<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> {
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
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        });
        rows.map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn list_pairing_links(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT id, scopes, subject, label, created_at, expires_at FROM auth_pairing_links WHERE revoked_at IS NULL AND consumed_at IS NULL ORDER BY created_at DESC";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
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
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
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
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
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

    pub fn turn_item_record(
        &self,
        thread_id: &str,
        turn_item_id: &str,
    ) -> Option<(String, String, String, String, Value)> {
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

    pub fn update_turn_item(
        &self,
        thread_id: &str,
        turn_item_id: &str,
        payload: &Value,
        status: &str,
    ) -> Result<(), String> {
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

    pub fn thread_payloads(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for row in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&row) {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    pub fn move_thread_workspace(
        &self,
        thread_id: &str,
        project_id: &str,
        worktree_path: Option<&str>,
        now: &str,
    ) -> Result<i64, String> {
        let conn = self.conn.lock().unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
                params![thread_id],
                |r| r.get(0),
            )
            .map_err(|_| format!("thread {thread_id} not found"))?;
        let mut thread: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        thread["projectId"] = json!(project_id);
        thread["worktreePath"] = match worktree_path {
            Some(p) => json!(p),
            None => Value::Null,
        };
        thread["updatedAt"] = json!(now);
        if thread.get("branch").is_some() {
            thread["branch"] = Value::Null;
        }
        if thread.get("branchPullRequest").is_some() {
            thread["branchPullRequest"] = Value::Null;
        }
        conn.execute(
            "UPDATE orchestration_v2_projection_threads SET project_id = ?2, updated_at = ?3, payload_json = ?4 WHERE thread_id = ?1",
            params![thread_id, project_id, now, thread.to_string()],
        )
        .map_err(|e| e.to_string())?;
        Self::append_thread_event(
            &conn,
            thread_id,
            "thread.metadata-updated",
            &format!("thread-workspace-move:{thread_id}:{now}"),
            now,
            &thread,
        )
        .map_err(|e| e.to_string())
    }

    pub fn find_task_folder(&self, candidates: &[String]) -> Result<Option<Value>, String> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock().unwrap();
        let n = candidates.len();
        let first = (1..=n)
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let second = (n + 1..=n * 2)
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT root, project_id, project_root, anchor, project_path, project_is_worktree, repositories_json
             FROM task_folders
             WHERE root IN ({first}) OR real_root IN ({second})
             ORDER BY length(root) DESC
             LIMIT 1"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let params: Vec<&dyn rusqlite::types::ToSql> = candidates
            .iter()
            .map(|c| c as &dyn rusqlite::types::ToSql)
            .chain(candidates.iter().map(|c| c as &dyn rusqlite::types::ToSql))
            .collect();
        let row = stmt
            .query_row(params.as_slice(), |r| {
                let repos: String = r.get(6)?;
                Ok(json!({
                    "root": r.get::<_, String>(0)?,
                    "projectId": r.get::<_, String>(1)?,
                    "projectRoot": r.get::<_, String>(2)?,
                    "anchor": r.get::<_, String>(3)?,
                    "projectPath": r.get::<_, String>(4)?,
                    "projectIsWorktree": r.get::<_, i64>(5)? != 0,
                    "repositories": serde_json::from_str::<Value>(&repos).unwrap_or(json!([])),
                }))
            })
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(row)
    }

    pub fn put_task_folder(&self, folder: &Value, now: &str) -> Result<(), String> {
        let root = folder
            .get("root")
            .and_then(Value::as_str)
            .ok_or("task folder root missing")?;
        let real_root = std::fs::canonicalize(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| root.to_string());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO task_folders (root, real_root, project_id, project_root, anchor, project_path, project_is_worktree, repositories_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(root) DO UPDATE SET real_root = excluded.real_root, project_path = excluded.project_path, project_is_worktree = excluded.project_is_worktree, repositories_json = excluded.repositories_json",
            params![
                root,
                real_root,
                folder.get("projectId").and_then(Value::as_str).unwrap_or(""),
                folder.get("projectRoot").and_then(Value::as_str).unwrap_or(""),
                folder.get("anchor").and_then(Value::as_str).unwrap_or(""),
                folder.get("projectPath").and_then(Value::as_str).unwrap_or(""),
                if folder.get("projectIsWorktree").and_then(Value::as_bool) == Some(true) { 1 } else { 0 },
                folder.get("repositories").cloned().unwrap_or_else(|| json!([])).to_string(),
                now,
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn layout_command_hash(
        &self,
        project_id: &str,
        kind: &str,
    ) -> Result<Option<String>, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT command_hash FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2",
            params![project_id, kind],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn set_layout_command_approval(
        &self,
        project_id: &str,
        kind: &str,
        command_hash: Option<&str>,
        now: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        match command_hash {
            None => conn
                .execute(
                    "DELETE FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2",
                    params![project_id, kind],
                )
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Some(hash) => conn
                .execute(
                    "INSERT INTO layout_command_approvals (project_id, kind, command_hash, approved_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(project_id, kind) DO UPDATE SET command_hash = excluded.command_hash, approved_at = excluded.approved_at",
                    params![project_id, kind, hash, now],
                )
                .map(|_| ())
                .map_err(|e| e.to_string()),
        }
    }

    pub fn linked_pull_request_threads(
        &self,
        host: &str,
        repository: &str,
        number: i64,
    ) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT t.thread_id, t.project_id, t.title, t.archived_at,
                    (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                      OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled
             FROM orchestration_v2_projection_threads AS t
             JOIN json_each(t.payload_json, '$.pullRequests') AS link
             WHERE t.deleted_at IS NULL
               AND lower(json_extract(link.value, '$.host')) = lower(?1)
               AND lower(json_extract(link.value, '$.repository')) = lower(?2)
               AND json_extract(link.value, '$.number') = ?3
               AND json_extract(link.value, '$.source') != 'stack-dismissed'
             ORDER BY t.updated_at DESC, t.thread_id ASC",
        ) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![host, repository, number], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "projectId": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "archivedAt": r.get::<_, Option<String>>(3)?,
                "settled": r.get::<_, i64>(4)? != 0,
            }))
        }) {
            out.extend(rows.flatten());
        }
        out
    }

    pub fn linked_issue_threads(
        &self,
        tracker: &str,
        host: &str,
        scope: &str,
        key: &str,
    ) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT t.thread_id, t.project_id, t.title, t.archived_at,
                    (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                      OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled
             FROM orchestration_v2_projection_threads AS t
             JOIN json_each(t.payload_json, '$.issues') AS link
             WHERE t.deleted_at IS NULL
               AND json_extract(link.value, '$.tracker') = ?1
               AND lower(json_extract(link.value, '$.host')) = lower(?2)
               AND lower(json_extract(link.value, '$.scope')) = lower(?3)
               AND json_extract(link.value, '$.key') = ?4
             ORDER BY t.updated_at DESC, t.thread_id ASC",
        ) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![tracker, host, scope, key], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "projectId": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "archivedAt": r.get::<_, Option<String>>(3)?,
                "settled": r.get::<_, i64>(4)? != 0,
            }))
        }) {
            out.extend(rows.flatten());
        }
        out
    }

    pub fn files_viewed(
        &self,
        provider: &str,
        host: &str,
        repository: &str,
        number: i64,
        viewer: &str,
    ) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT path FROM pull_request_files_viewed
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND number = ?4 AND viewer = ?5",
        ) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![provider, host, repository, number, viewer], |r| {
            Ok(json!({ "path": r.get::<_, String>(0)?, "state": "viewed" }))
        }) {
            out.extend(rows.flatten());
        }
        out
    }

    pub fn set_file_viewed(
        &self,
        provider: &str,
        host: &str,
        repository: &str,
        number: i64,
        viewer: &str,
        path: &str,
        viewed: bool,
        revision: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        if viewed {
            conn.execute(
                "INSERT OR REPLACE INTO pull_request_files_viewed
                 (provider, host, repository, number, viewer, path, revision, viewed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    provider,
                    host,
                    repository,
                    number,
                    viewer,
                    path,
                    revision,
                    crate::auth::iso(crate::auth::now_ms())
                ],
            )
            .map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                "DELETE FROM pull_request_files_viewed
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND number = ?4 AND viewer = ?5 AND path = ?6",
                params![provider, host, repository, number, viewer, path],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn review_guide(&self, host: &str, repository: &str, number: i64) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT guide_json FROM pull_request_review_guides WHERE host = ?1 AND repository = ?2 AND number = ?3",
            params![host, repository, number],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn put_review_guide(
        &self,
        host: &str,
        repository: &str,
        number: i64,
        guide: &Value,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO pull_request_review_guides (host, repository, number, guide_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![host, repository, number, guide.to_string()],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn issue_tracker_binding(&self, project_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT tracker, scope, additional_scopes, account_id FROM issue_tracker_bindings WHERE project_id = ?1",
            params![project_id],
            |r| {
                let additional: String = r.get(2)?;
                let mut v = json!({
                    "tracker": r.get::<_, String>(0)?,
                    "scope": r.get::<_, String>(1)?,
                });
                let extra: Value = serde_json::from_str(&additional).unwrap_or(json!([]));
                if extra.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                    v["additionalScopes"] = extra;
                }
                if let Some(account) = r.get::<_, Option<String>>(3)? {
                    v["accountId"] = json!(account);
                }
                Ok(v)
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn issue_tracker_bindings(&self) -> Vec<(String, Value)> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare("SELECT project_id FROM issue_tracker_bindings") else {
            return out;
        };
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .ok()
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        drop(stmt);
        drop(conn);
        for id in ids {
            if let Some(binding) = self.issue_tracker_binding(&id) {
                out.push((id, binding));
            }
        }
        out
    }

    pub fn bind_issue_tracker(&self, project_id: &str, binding: &Value) -> Result<(), String> {
        let tracker = binding.get("tracker").and_then(Value::as_str).unwrap_or("");
        let scope = binding.get("scope").and_then(Value::as_str).unwrap_or("");
        if tracker.is_empty() || scope.is_empty() {
            return Err("binding requires tracker and scope".into());
        }
        let additional = binding
            .get("additionalScopes")
            .cloned()
            .unwrap_or(json!([]))
            .to_string();
        let account = binding.get("accountId").and_then(Value::as_str);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO issue_tracker_bindings
             (project_id, tracker, scope, updated_at, additional_scopes, account_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                project_id,
                tracker,
                scope,
                crate::auth::iso(crate::auth::now_ms()),
                additional,
                account
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn unbind_issue_tracker(&self, project_id: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM issue_tracker_bindings WHERE project_id = ?1",
            params![project_id],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Accounts added beside each tracker's first, oldest first.
    pub fn list_issue_tracker_accounts(&self) -> Vec<(String, String)> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT tracker, account_id FROM issue_tracker_accounts ORDER BY created_at, account_id",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .ok()
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn add_issue_tracker_account(
        &self,
        tracker: &str,
        account_id: &str,
        created_at: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO issue_tracker_accounts (tracker, account_id, created_at) VALUES (?1, ?2, ?3)",
            params![tracker, account_id, created_at],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Removes an account's bindings; an added account is also forgotten.
    pub fn remove_issue_tracker_account(
        &self,
        tracker: &str,
        account_id: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        match account_id {
            None => conn
                .execute(
                    "DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id IS NULL",
                    params![tracker],
                )
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Some(id) => {
                conn.execute(
                    "DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id = ?2",
                    params![tracker, id],
                )
                .map_err(|e| e.to_string())?;
                conn.execute(
                    "DELETE FROM issue_tracker_accounts WHERE tracker = ?1 AND account_id = ?2",
                    params![tracker, id],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
        }
    }

    pub fn clear_issue_tracker_bindings(&self, tracker: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM issue_tracker_bindings WHERE tracker = ?1",
            params![tracker],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

fn parse_scopes(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_else(|_| {
        crate::auth::PERMISSIONS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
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
            .query_row(
                "SELECT MAX(migration_id) FROM effect_sql_migrations",
                [],
                |r| r.get(0),
            )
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
        db.insert_session("s1", "browser-session-cookie", "a", "b")
            .unwrap();
        assert!(db.session_active("s1"));
        assert!(db.session_active("unknown"));
    }

    #[test]
    fn windowed_projection_keeps_the_latest_turn_items() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"thread","projectId":"project","title":"Test",
            "providerInstanceId":"codex","runtimeMode":"full-access","interactionMode":"default",
            "createdAt":now,"updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        for index in 0..4 {
            db.add_user_message(
                "thread",
                &format!("message-{index}"),
                &json!({"text":format!("Turn {index}")}),
                &format!("dispatch-{index}"),
                "queued",
                now,
            )
            .unwrap();
        }
        let full = db.thread_projection("thread").unwrap();
        let windowed = db.thread_projection_window("thread", Some(2)).unwrap();
        assert_eq!(full["turnItems"].as_array().unwrap().len(), 4);
        assert_eq!(windowed["turnItems"].as_array().unwrap().len(), 2);
        assert_eq!(
            windowed["turnItems"][1]["text"],
            full["turnItems"][3]["text"]
        );
    }
}
