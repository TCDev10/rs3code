use crate::db::Database;
use crate::orchestration_runtime;
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread, ProviderTurn};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) struct Projection<'a> {
    pub state: &'a AppState,
    pub thread: &'a str,
    pub turn: &'a ProviderTurn,
    items: HashSet<String>,
    next_publish: std::time::Instant,
}

impl<'a> Projection<'a> {
    pub fn new(
        state: &'a AppState,
        thread: &'a str,
        turn: &'a ProviderTurn,
    ) -> Result<Self, String> {
        orchestration_runtime::session_started(state, thread, turn)?;
        Ok(Self {
            state,
            thread,
            turn,
            items: HashSet::new(),
            next_publish: std::time::Instant::now(),
        })
    }

    pub fn set_native(&self, native: &str) {
        self.state
            .db
            .set_native_thread_id(self.thread, &self.turn.run, native, &self.turn.cwd);
    }

    pub fn set_native_turn(&self, native: &str) -> Result<(), String> {
        self.state
            .db
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE orchestration_v2_projection_runs
             SET payload_json=json_set(payload_json,'$.rs3NativeTurnId',?3)
             WHERE thread_id=?1 AND run_id=?2 AND status IN ('starting','running','waiting')",
                params![self.thread, self.turn.run, native],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn item(&mut self, key: &str, status: &str, fields: Value) -> Result<(), String> {
        let run = &self.turn.run;
        let id = format!("turn-item:rs3:{run}:provider:{key}");
        let time = now();
        let mut connection = self.state.db.conn.lock().unwrap();
        let tx = connection.transaction().map_err(|e| e.to_string())?;
        let root = orchestration_runtime::active_root(&tx, self.thread, run)?;
        let existing = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![self.thread, id], |row| row.get::<_, String>(0),
        ).optional().map_err(|e| e.to_string())?;
        let mut item = existing
            .as_deref()
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .unwrap_or_else(|| {
                json!({
                    "id": id, "threadId": self.thread, "runId": run, "nodeId": root,
                    "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
                    "parentItemId": null, "ordinal": Database::next_turn_ordinal(&tx, self.thread),
                    "title": null, "startedAt": time,
                })
            });
        let terminal = matches!(status, "completed" | "failed" | "cancelled" | "interrupted");
        item["status"] = json!(status);
        item["updatedAt"] = json!(time);
        item["completedAt"] = if terminal { json!(time) } else { Value::Null };
        if let Some(fields) = fields.as_object() {
            item.as_object_mut()
                .expect("item is a record")
                .extend(fields.clone());
        }
        if item["type"] == "reasoning" || item["type"] == "assistant_message" {
            item["streaming"] = json!(!terminal);
        }
        if existing.is_some() {
            tx.execute(
                "UPDATE orchestration_v2_projection_turn_items SET payload_json=?3,status=?4,updated_at=?5,type=?6 WHERE thread_id=?1 AND turn_item_id=?2",
                params![self.thread, id, item.to_string(), status, time, item["type"].as_str()],
            ).map_err(|e| e.to_string())?;
        } else {
            orchestration_runtime::add_item(&tx, &item)?;
        }
        if item["type"] == "assistant_message" {
            let message = json!({
                "createdBy": "agent", "creationSource": "provider", "id": item["messageId"],
                "threadId": self.thread, "runId": run, "nodeId": root, "role": "assistant", "text": item["text"],
                "attachments": [], "streaming": !terminal, "createdAt": item["startedAt"], "updatedAt": time,
            });
            tx.execute(
                "INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
                 VALUES (?1,?2,?3,?4,'assistant',?5,?6,?7,?8)
                 ON CONFLICT(message_id) DO UPDATE SET streaming=excluded.streaming,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![item["messageId"].as_str(), self.thread, run, root, !terminal, item["startedAt"].as_str(), time, message.to_string()],
            ).map_err(|e| e.to_string())?;
            Database::append_thread_event(&tx, self.thread, "message.updated", "", &time, &message)
                .map_err(|e| e.to_string())?;
        }
        let child_message = if item["type"] == "subagent" {
            let child = item["childThreadId"]
                .as_str()
                .ok_or("Missing subagent thread ID.")?;
            Self::subagent_thread(&tx, self.thread, child, &item, &time)?;

            let task = json!({
                "id":item["subagentId"],"threadId":self.thread,"runId":run,"parentNodeId":root,
                "origin":"provider_native","createdBy":"agent","driver":self.turn.driver,"providerInstanceId":self.turn.instance,
                "providerThreadId":null,"childThreadId":child,"nativeTaskRef":null,"prompt":item["prompt"],
                "title":item["title"],"model":null,"status":status,"result":item["result"],
                "startedAt":item["startedAt"],"updatedAt":time,"completedAt":item["completedAt"],
            });
            tx.execute(
                "INSERT INTO orchestration_v2_projection_subagents
                 (subagent_id,thread_id,run_id,parent_node_id,provider,provider_thread_id,origin,status,started_at,completed_at,updated_at,payload_json,driver,provider_instance_id,child_thread_id)
                 VALUES (?1,?2,?3,?4,?5,NULL,'provider_native',?6,?7,?8,?9,?10,?5,?11,?12)
                 ON CONFLICT(subagent_id) DO UPDATE SET status=excluded.status,completed_at=excluded.completed_at,
                    updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![item["subagentId"].as_str(),self.thread,run,root,self.turn.driver,status,
                    item["startedAt"].as_str(),item["completedAt"].as_str(),time,task.to_string(),self.turn.instance,child],
            ).map_err(|error| error.to_string())?;
            Database::append_thread_event(&tx, self.thread, "subagent.updated", "", &time, &task)
                .map_err(|error| error.to_string())?;
            terminal.then(|| {
                (
                    child.to_owned(),
                    item["result"].as_str().unwrap_or_default().to_owned(),
                )
            })
        } else {
            None
        };
        let seq =
            Database::append_thread_event(&tx, self.thread, "turn-item.updated", "", &time, &item)
                .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        drop(connection);
        if let Some((child, text)) = child_message {
            let run = format!("run:thread:{child}:ordinal:1");
            let child_seq = self
                .state
                .db
                .add_assistant_message(&child, &run, &text, status, &time)?;
            publish_shell(self.state, &child, child_seq);
            publish_thread(self.state, &child);
        }
        if terminal {
            self.items.remove(key);
        } else {
            self.items.insert(key.to_owned());
        }
        let publish_at = std::time::Instant::now();
        if terminal || publish_at >= self.next_publish {
            publish_shell(self.state, self.thread, seq);
            publish_thread(self.state, self.thread);
            self.next_publish = publish_at + std::time::Duration::from_millis(50);
        }
        Ok(())
    }

    fn subagent_thread(
        conn: &rusqlite::Connection,
        parent: &str,
        child: &str,
        item: &Value,
        time: &str,
    ) -> Result<(), String> {
        let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
            [child],|row|row.get(0)).map_err(|error|error.to_string())?;
        if exists {
            return Ok(());
        }
        let parent_row: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [parent],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let root: Value = serde_json::from_str(&parent_row).map_err(|error| error.to_string())?;
        let thread = json!({
            "id":child,"projectId":root["projectId"],"title":item["title"].as_str().unwrap_or("Subagent"),
            "providerInstanceId":item["providerInstanceId"],"modelSelection":root["modelSelection"],"runtimeMode":root["runtimeMode"],
            "interactionMode":"default","branch":root["branch"],"worktreePath":root["worktreePath"],
            "activeProviderThreadId":null,"createdBy":"agent","creationSource":"provider","createdAt":time,"updatedAt":time,
            "lineage":{"parentThreadId":parent,"relationshipToParent":"subagent","rootThreadId":root["lineage"]["rootThreadId"].as_str().unwrap_or(parent)},
            "forkedFrom":{"type":"node","nodeId":item["subagentId"]},"archivedAt":null,"deletedAt":null,"settledAt":null,
            "settledOverride":null,"lastVisitedAt":null,
        });
        Database::insert_thread(conn, &thread, child, time)?;
        Database::append_thread_event(conn, child, "thread.created", "", time, &thread)
            .map_err(|error| error.to_string())?;
        Database::insert_user_turn(
            conn,
            &thread,
            child,
            &format!("message:{child}:prompt"),
            &json!({"text":item["prompt"],"attachments":[],"createdBy":"agent","creationSource":"provider"}),
            "",
            "running",
            time,
        )?;
        Ok(())
    }

    pub fn subagent(
        &mut self,
        key: &str,
        status: &str,
        title: Option<&str>,
        prompt: &str,
        result: Option<&str>,
    ) -> Result<(), String> {
        self.item(&format!("subagent:{key}"), status, json!({
            "type":"subagent","subagentId":format!("node:rs3:{}:subagent:{key}",self.turn.run),
            "origin":"provider_native","driver":self.turn.driver,"providerInstanceId":self.turn.instance,
            "childThreadId":format!("thread:rs3:{}:subagent:{key}",self.turn.run),"title":title,"prompt":prompt,"result":result,
        }))
    }

    pub fn assistant(&mut self, text: &str) -> Result<(), String> {
        self.item(
            "answer",
            "running",
            json!({
                "type": "assistant_message", "phase": "final_answer",
                "messageId": format!("message:rs3:{}:provider", self.turn.run), "text": text,
            }),
        )
    }

    pub fn failure(&mut self, message: &str) {
        let normalized = message.to_ascii_lowercase();
        let limited = [
            "rate limit",
            "usage limit",
            "quota",
            "resource_exhausted",
            "too many requests",
            "429",
        ]
        .iter()
        .any(|marker| normalized.contains(marker));
        let class = if limited {
            "usage_limit"
        } else {
            "provider_error"
        };
        let _ = self.item(
            "failure",
            "failed",
            json!({
                "type": "error",
                "failure": {"class": class, "message": message, "code": null, "retryable": limited},
            }),
        );
    }

    pub fn settle(&mut self, status: &str) {
        for key in std::mem::take(&mut self.items) {
            let status = if status == "completed" && matches!(key.as_str(), "answer" | "thought") {
                "completed"
            } else if status == "failed" {
                "failed"
            } else {
                "interrupted"
            };
            let _ = self.item(&key, status, Value::Null);
        }
    }
}

impl Drop for Projection<'_> {
    fn drop(&mut self) {
        self.settle("interrupted");
        orchestration_runtime::session_ended(self.state, self.thread, &self.turn.run);
        crate::mcp_gateway::revoke_provider_session(
            self.state,
            &format!("session:rs3:{}", self.turn.run),
        );
    }
}
