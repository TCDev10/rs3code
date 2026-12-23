use super::codex_store::{field, persist, records, write, Record};
use crate::db::Database;
use crate::threads::now;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn native_ref(id: &str) -> Value {
    json!({"driver":"codex","nativeId":id,"strength":"strong"})
}

pub(super) fn queued(db: &Database, thread: &str) -> Result<Vec<Value>, String> {
    records(db, thread, "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND provider='codex' AND status='queued' ORDER BY json_extract(payload_json,'$.queuePosition'),ordinal")
}

pub(super) fn enqueue(db: &Database, thread: &Value, cmd: &Value) -> Result<i64, String> {
    let thread_id = field(thread, "id");
    let mut existing = if cmd["dispatchMode"]["type"] == "restart_active" {
        queued(db, thread_id)?
    } else {
        Vec::new()
    };
    write(db, thread_id, Some(cmd), |conn, timestamp, seq| {
        let (ordinal, queue_position): (i64, i64) = conn.query_row(
            "SELECT COALESCE(MAX(ordinal),0)+1, COALESCE(MAX(CASE WHEN status='queued' THEN json_extract(payload_json,'$.queuePosition') END),0)+1 FROM orchestration_v2_projection_runs WHERE thread_id=?1",
            [thread_id], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let run_id = format!("run:thread:{thread_id}:ordinal:{ordinal}");
        let mut run = json!({
            "id": run_id, "threadId": thread_id, "ordinal": ordinal,
            "providerInstanceId": thread["providerInstanceId"],
            "modelSelection": cmd.get("modelSelection").unwrap_or(&thread["modelSelection"]),
            "userMessageId": cmd["messageId"], "rootNodeId": format!("node:{run_id}"),
            "providerThreadId": null, "activeAttemptId": null,
            "status":"queued", "queuePosition":queue_position, "requestedAt":timestamp,
            "queueHeld": thread["_codexQueueHeld"]==true,
            "startedAt":null, "completedAt":null, "checkpointId":null, "contextHandoffId":null,
            "freshContext":cmd["freshContext"]==true
        });
        let deferred = cmd["dispatchMode"]["type"] == "defer_start";
        if deferred {
            run["status"] = json!("preparing");
            run["workspacePreparation"] = cmd["dispatchMode"]
                .get("workspaceStrategy")
                .cloned()
                .unwrap_or(json!({"type":"root"}));
            super::codex_app_server::preparation::start_projection(
                conn,
                &run,
                timestamp,
                field(cmd, "commandId"),
                seq,
            )?;
        }
        for key in ["outputSchema", "sourcePlanRef", "explicitQueue"] {
            if let Some(value) = cmd.get(key) {
                run[key] = value.clone();
            }
        }
        if cmd["dispatchMode"]["type"] == "restart_active" {
            run["queuePosition"] = json!(1);
            for (index, queued) in existing.iter_mut().enumerate() {
                queued["queuePosition"] = json!(index + 2);
                persist(
                    conn,
                    thread_id,
                    Record::Run,
                    queued,
                    timestamp,
                    field(cmd, "commandId"),
                    seq,
                )?;
            }
        }
        record_input(conn, &run, cmd, "turn_start", timestamp, seq)?;
        let mut root = root_node(&run);
        root["status"] = json!("pending");
        persist(
            conn,
            thread_id,
            Record::Node,
            &mut root,
            timestamp,
            field(cmd, "commandId"),
            seq,
        )?;
        persist(
            conn,
            thread_id,
            Record::NewRun,
            &mut run,
            timestamp,
            field(cmd, "commandId"),
            seq,
        )
    })
}

pub(super) fn record_input(
    conn: &Connection,
    run: &Value,
    cmd: &Value,
    intent: &str,
    timestamp: &str,
    seq: &mut i64,
) -> rusqlite::Result<()> {
    let thread = field(run, "threadId");
    let id = field(cmd, "messageId");
    let prior: Option<(String, Option<String>, String)> = conn.query_row(
        "SELECT thread_id,run_id,created_at FROM orchestration_v2_projection_messages WHERE message_id=?1",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    if prior.as_ref().is_some_and(|(owner, run_id, _)| {
        owner != thread || run_id.as_deref() != Some(field(run, "id"))
    }) {
        return Err(rusqlite::Error::InvalidParameterName(
            "messageId is already in use".into(),
        ));
    }
    let created = prior
        .as_ref()
        .map(|(_, _, created)| created.as_str())
        .unwrap_or(timestamp);
    let mut message = json!({
        "id":id, "threadId":thread, "runId":run["id"], "nodeId":run["rootNodeId"], "role":"user",
        "text":field(cmd,"text"), "attachments":cmd.get("attachments").cloned().unwrap_or(json!([])),
        "createdBy":cmd.get("createdBy").cloned().unwrap_or(json!("user")),
        "creationSource":cmd.get("creationSource").cloned().unwrap_or(json!("web")),
        "streaming":false,"createdAt":created,"updatedAt":timestamp
    });
    let mut item = item_base(
        run,
        &format!("turn-item:message:{id}"),
        &run["rootNodeId"],
        "",
        created,
    );
    item.as_object_mut().unwrap().extend(
        message
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "text" | "attachments" | "createdBy" | "creationSource"
                )
            })
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    item["type"] = json!("user_message");
    item["messageId"] = json!(id);
    item["inputIntent"] = json!(intent);
    terminalize(&mut item, "completed", timestamp);
    for (record, value) in [(Record::Message, &mut message), (Record::Item, &mut item)] {
        persist(
            conn,
            thread,
            record,
            value,
            timestamp,
            field(cmd, "commandId"),
            seq,
        )?;
    }
    Ok(())
}

pub(super) fn latest_started(db: &Database, thread: &str) -> Option<Value> {
    records(db,thread,"SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status!='queued' AND json_extract(payload_json,'$.startedAt') IS NOT NULL ORDER BY ordinal DESC LIMIT 1").ok()?.pop()
}

pub(super) fn check_message_id(db: &Database, id: &str) -> Result<(), String> {
    let conn = db.conn.lock().unwrap();
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE message_id=?1)",
            [id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists {
        Err("Message id is already in use".into())
    } else {
        Ok(())
    }
}

pub(super) fn user_message(db: &Database, id: &str) -> Result<Value, String> {
    records(
        db,
        id,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1",
    )?
    .pop()
    .ok_or_else(|| "Queued Codex message is missing".into())
}

pub(super) fn root_node(run: &Value) -> Value {
    json!({
        "id":run["rootNodeId"],"threadId":run["threadId"],"runId":run["id"],
        "parentNodeId":null,"rootNodeId":run["rootNodeId"],"kind":"root_turn","status":"running",
        "countsForRun":true,"providerThreadId":run["providerThreadId"],"providerTurnId":null,
        "nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,
        "startedAt":run["startedAt"],"completedAt":run["completedAt"]
    })
}

pub(super) fn item_base(run: &Value, id: &str, node: &Value, native: &str, ts: &str) -> Value {
    json!({
        "id":id,"threadId":run["threadId"],"runId":run["id"],"nodeId":node,
        "providerThreadId":run["providerThreadId"],"providerTurnId":null,
        "nativeItemRef":if native.is_empty(){Value::Null}else{native_ref(native)},
        "parentItemId":null,"status":"running","title":null,"startedAt":ts,
        "completedAt":null,"updatedAt":ts
    })
}

pub(super) fn terminalize(value: &mut Value, status: &str, ts: &str) {
    value["status"] = json!(status);
    value["completedAt"] = json!(ts);
    if value.get("streaming").is_some() {
        value["streaming"] = json!(false);
    }
    if value.get("updatedAt").is_some() {
        value["updatedAt"] = json!(ts);
    }
}

pub(super) fn update_run(
    db: &Database,
    run: &mut Value,
    status: &str,
    command: Option<&Value>,
) -> Result<i64, String> {
    let thread = field(run, "threadId").to_owned();
    write(db, &thread, command, |conn, ts, seq| {
        run["status"] = json!(status);
        run["queuePosition"] = Value::Null;
        if status == "starting" {
            run["startedAt"] = json!(ts);
        }
        let mut root = root_node(run);
        if matches!(status, "failed" | "cancelled" | "interrupted") {
            terminalize(run, status, ts);
            terminalize(&mut root, status, ts);
        }
        let command = command.map(|c| field(c, "commandId")).unwrap_or("");
        persist(conn, &thread, Record::Run, run, ts, command, seq)?;
        persist(conn, &thread, Record::Node, &mut root, ts, command, seq)
    })
}

pub(super) fn saved_native(db: &Database, thread: &str, instance: &str) -> Option<String> {
    let conn = db.conn.lock().unwrap();
    let (active, native): (Option<String>, Option<String>) = conn.query_row(
        "SELECT t.active_provider_thread_id, json_extract(p.payload_json,'$.nativeThreadRef.nativeId') FROM orchestration_v2_projection_threads AS t LEFT JOIN orchestration_v2_projection_provider_threads AS p ON p.provider_thread_id=t.active_provider_thread_id AND COALESCE(p.provider_instance_id,p.provider)=?2 WHERE t.thread_id=?1",
        params![thread,instance], |r| Ok((r.get(0)?, r.get(1)?)),
    ).ok()?;
    native.or_else(|| {
        active
            .as_deref()?
            .strip_prefix("rs3-native:")
            .map(str::to_owned)
    })
}

pub(super) struct Turn {
    pub run: Value,
    pub native: String,
    pub provider_thread: Value,
    pub provider_turn: Value,
    attempt: Value,
    root: Value,
    items: BTreeMap<String, Value>,
    requests: BTreeMap<String, Value>,
    agents: BTreeMap<String, String>,
    child_source: Option<String>,
}

impl Turn {
    pub fn open(
        db: &Database,
        mut run: Value,
        native_thread: &str,
        native_turn: &str,
        session_id: &str,
    ) -> Result<Self, String> {
        let thread = field(&run, "threadId").to_owned();
        let run_id = field(&run, "id").to_owned();
        let instance = field(&run, "providerInstanceId");
        let timestamp = now();
        let provider_id = format!("provider-thread:codex:{instance}:{native_thread}");
        let turn_id = format!("provider-turn:codex:{instance}:{native_turn}");
        let attempt_id = format!("attempt:{run_id}:1");
        let mut provider_thread = json!({
            "id":provider_id,"driver":"codex","providerInstanceId":instance,"providerSessionId":session_id,
            "appThreadId":thread,"ownerNodeId":null,"nativeThreadRef":native_ref(native_thread),
            "nativeConversationHeadRef":null,"status":"active","firstRunOrdinal":run["ordinal"],
            "lastRunOrdinal":run["ordinal"],"handoffIds":[],"forkedFrom":null,"createdAt":timestamp,"updatedAt":timestamp
        });
        let mut attempt = json!({
            "id":attempt_id,"nativeThreadId":native_thread,"runId":run_id,"attemptOrdinal":1,
            "rootNodeId":run["rootNodeId"],"providerInstanceId":instance,"providerThreadId":provider_id,
            "providerTurnId":turn_id,"reason":"initial","status":"running","startedAt":timestamp,"completedAt":null
        });
        let mut provider_turn = json!({
            "id":turn_id,"providerThreadId":provider_id,"nodeId":run["rootNodeId"],"runAttemptId":attempt_id,
            "nativeTurnRef":native_ref(native_turn),"nativeThreadRef":native_ref(native_thread),
            "ordinal":run["ordinal"],"status":"running","startedAt":timestamp,"completedAt":null
        });
        run["providerThreadId"] = json!(provider_id);
        run["activeAttemptId"] = json!(attempt_id);
        run["status"] = json!("running");
        let mut root = root_node(&run);
        root["providerTurnId"] = json!(turn_id);
        write(db, &thread, None, |conn, ts, seq| {
            let previous: Option<String> = conn.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",
                [&provider_id], |r| r.get(0),
            ).optional()?;
            if let Some(previous) = previous.and_then(|v| serde_json::from_str::<Value>(&v).ok()) {
                for key in ["createdAt", "firstRunOrdinal", "handoffIds", "forkedFrom"] {
                    provider_thread[key] = previous[key].clone();
                }
            }
            conn.execute("UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?2,payload_json=json_set(payload_json,'$.activeProviderThreadId',?2) WHERE thread_id=?1",params![thread,provider_id])?;
            for (record, value) in [
                (Record::Thread, &mut provider_thread),
                (Record::Run, &mut run),
                (Record::Node, &mut root),
                (Record::Attempt, &mut attempt),
                (Record::Turn, &mut provider_turn),
            ] {
                persist(conn, &thread, record, value, ts, "", seq)?;
            }
            Ok(())
        })?;
        Ok(Self {
            run,
            native: native_turn.into(),
            provider_thread,
            provider_turn,
            attempt,
            root,
            items: BTreeMap::new(),
            requests: BTreeMap::new(),
            agents: BTreeMap::new(),
            child_source: None,
        })
    }

    pub fn item(
        &mut self,
        db: &Database,
        native: &str,
        kind: &str,
        data: Value,
        status: &str,
        delta: Option<(&str, &str)>,
    ) -> Result<i64, String> {
        let thread = field(&self.run, "threadId");
        let key = format!("{kind}:{native}");
        let id = format!(
            "turn-item:{}:{key}",
            self.provider_turn["id"].as_str().unwrap_or("")
        );
        let node_id = json!(format!("node:{id}"));
        let previous = self.items.get(&key);
        let mut item = previous
            .cloned()
            .unwrap_or_else(|| item_base(&self.run, &id, &node_id, native, &now()));
        if previous.is_none() {
            self.set_parent_for_new_item(&mut item);
        }
        item["providerTurnId"] = self.provider_turn["id"].clone();
        item["type"] = json!(kind);
        let required = match kind {
            "assistant_message" | "reasoning" => Some(("text", json!(""))),
            "proposed_plan" => Some(("markdown", json!(""))),
            "command_execution" => Some(("input", json!(""))),
            "dynamic_tool" => Some(("toolName", Value::Null)),
            _ => None,
        };
        if let Some((key, value)) = required {
            item.as_object_mut().unwrap().entry(key).or_insert(value);
        }
        if kind == "dynamic_tool" {
            item.as_object_mut()
                .unwrap()
                .entry("input")
                .or_insert(Value::Null);
        }

        if let Some(data) = data.as_object() {
            item.as_object_mut().unwrap().extend(data.clone());
        }
        if let Some((field_name, text)) = delta {
            item[field_name] = json!(format!("{}{text}", field(&item, field_name)));
        }
        item["status"] = json!(status);
        if item.get("streaming").is_some() {
            item["streaming"] = json!(status == "running");
        }
        let sequence = write(db, thread, None, |conn, ts, seq| {
            item["updatedAt"] = json!(ts);
            if !matches!(status, "running" | "waiting" | "pending") {
                terminalize(&mut item, status, ts);
            }
            self.persist_item(conn, &mut item, ts, seq)
        })?;
        self.items.insert(key, item);
        Ok(sequence)
    }

    pub fn token_usage(&mut self, db: &Database, usage: &Value) -> Result<i64, String> {
        let last = &usage["last"];
        let used = last["totalTokens"].as_i64().unwrap_or(0).max(0);
        self.provider_turn["tokenUsage"] = json!({
            "usedTokens": used,
            "maxTokens": usage.get("modelContextWindow").cloned().unwrap_or(Value::Null),
            "inputTokens": last["inputTokens"].as_i64().unwrap_or(0).max(0),
            "cachedInputTokens": last["cachedInputTokens"].as_i64().unwrap_or(0).max(0),
            "outputTokens": last["outputTokens"].as_i64().unwrap_or(0).max(0),
            "reasoningOutputTokens": last["reasoningOutputTokens"].as_i64().unwrap_or(0).max(0),
            "updatedAt": now(),
        });
        let thread = field(&self.run, "threadId").to_owned();
        write(db, &thread, None, |conn, ts, seq| {
            persist(
                conn,
                &thread,
                Record::Turn,
                &mut self.provider_turn,
                ts,
                "",
                seq,
            )
        })
    }

    pub fn agent(
        &mut self,
        db: &Database,
        item: &str,
        native: &str,
        data: Value,
        status: &str,
    ) -> Result<(), String> {
        self.agents.insert(native.into(), item.into());
        self.item(db, item, "subagent", data, status, None)?;
        Ok(())
    }

    pub fn set_child_source(&mut self, thread: Option<&str>) {
        self.child_source = thread.and_then(|id| self.agents.get(id)).cloned();
    }

    fn set_parent_for_new_item(&self, item: &mut Value) {
        if let Some(native) = &self.child_source {
            let parent = format!(
                "turn-item:{}:subagent:{native}",
                field(&self.provider_turn, "id")
            );
            if item["id"] != parent {
                item["parentItemId"] = json!(parent);
            }
        }
    }

    pub fn has_native_item(&self, id: &str) -> bool {
        self.items.values().any(|item| {
            item["nativeItemRef"]["nativeId"] == id
                && !matches!(field(item, "status"), "running" | "waiting" | "pending")
        })
    }

    pub fn knows_agent(&self, native: &str) -> bool {
        self.agents.contains_key(native)
    }

    pub fn agent_status(
        &mut self,
        db: &Database,
        native: &str,
        agent: &Value,
        status: &str,
    ) -> Result<(), String> {
        if let Some(item) = self.agents.get(native).cloned() {
            self.item(
                db,
                &item,
                "subagent",
                if agent["message"].is_string() {
                    json!({"result":agent["message"]})
                } else {
                    json!({})
                },
                status,
                None,
            )?;
        }
        Ok(())
    }

    fn persist_item(
        &self,
        conn: &Connection,
        item: &mut Value,
        ts: &str,
        seq: &mut i64,
    ) -> rusqlite::Result<()> {
        let thread = field(&self.run, "threadId");
        let kind = field(item, "type");
        let node_kind = match kind {
            "assistant_message" | "reasoning" | "todo_list" | "approval_request"
            | "user_input_request" | "subagent" => kind,
            "proposed_plan" => "plan",
            "system_notice" | "error" | "run_interrupt_request" | "run_interrupt_result" => {
                "system"
            }
            _ => "tool_call",
        };
        let parent_node = item["parentItemId"]
            .as_str()
            .map(|id| json!(format!("node:{id}")))
            .unwrap_or_else(|| self.root["id"].clone());
        let mut node = json!({
            "id":item["nodeId"],"threadId":thread,"runId":item["runId"],"parentNodeId":parent_node,
            "rootNodeId":self.root["id"],"kind":node_kind,"status":item["status"],"countsForRun":false,
            "providerThreadId":item["providerThreadId"],"providerTurnId":item["providerTurnId"],"nativeItemRef":item["nativeItemRef"],
            "runtimeRequestId":item["requestId"],"checkpointScopeId":null,"startedAt":item["startedAt"],"completedAt":item["completedAt"]
        });
        persist(conn, thread, Record::Node, &mut node, ts, "", seq)?;
        if kind == "assistant_message" {
            item["messageId"] = json!(format!("message:{}", field(item, "id")));
            let mut message = json!({
                "id":item["messageId"],"threadId":thread,"runId":item["runId"],"nodeId":item["nodeId"],
                "role":"assistant","text":item["text"],"attachments":[],"createdBy":"agent",
                "creationSource":"provider","streaming":item["streaming"],"createdAt":item["startedAt"],"updatedAt":ts
            });
            persist(conn, thread, Record::Message, &mut message, ts, "", seq)?;
        } else if matches!(kind, "proposed_plan" | "todo_list") {
            let plan_id = format!("plan:{}", field(item, "id"));
            let status = match (kind, field(item, "status")) {
                ("proposed_plan", "completed") => "active",
                ("todo_list", "completed") => "completed",
                (_, "interrupted" | "failed" | "cancelled") => "superseded",
                _ => "draft",
            };
            let mut plan = json!({
                "id":plan_id,"threadId":thread,"runId":item["runId"],"nodeId":item["nodeId"],"kind":kind,"status":status
            });
            for key in ["markdown", "steps", "explanation"] {
                if let Some(value) = item.get(key) {
                    plan[key] = value.clone();
                }
            }
            item["planId"] = json!(plan_id);
            persist(conn, thread, Record::Plan, &mut plan, ts, "", seq)?;
        } else if kind == "subagent" {
            item["subagentId"] = item["nodeId"].clone();
            let mut agent = json!({
                "id":item["subagentId"],"threadId":thread,"runId":item["runId"],"parentNodeId":parent_node,
                "origin":"provider_native","createdBy":"agent","driver":"codex","providerInstanceId":item["providerInstanceId"],
                "providerThreadId":item["providerThreadId"],"childThreadId":null,"nativeTaskRef":item["nativeItemRef"],
                "prompt":item["prompt"],"title":item["title"],"model":null,"status":item["status"],"result":item["result"],
                "startedAt":item["startedAt"],"completedAt":item["completedAt"],"updatedAt":ts
            });
            persist(conn, thread, Record::Subagent, &mut agent, ts, "", seq)?;
        }
        persist(conn, thread, Record::Item, item, ts, "", seq)
    }

    pub fn request(
        &mut self,
        db: &Database,
        id: &str,
        native: &str,
        kind: &str,
        session: &str,
        data: Value,
    ) -> Result<i64, String> {
        let thread = field(&self.run, "threadId");
        let node = json!(format!("node:{id}"));
        let mut item = item_base(&self.run, &format!("turn-item:{id}"), &node, native, &now());
        self.set_parent_for_new_item(&mut item);
        item["providerTurnId"] = self.provider_turn["id"].clone();
        item["requestId"] = json!(id);
        item["status"] = json!("waiting");
        item["type"] = json!(if kind == "user_input" {
            "user_input_request"
        } else {
            "approval_request"
        });
        item.as_object_mut()
            .unwrap()
            .extend(data.as_object().unwrap().clone());
        let mut request = json!({
            "id":id,"nodeId":node,"providerTurnId":self.provider_turn["id"],"nativeRequestRef":native_ref(native),
            "kind":kind,"status":"pending","responseCapability":{"type":"live","providerSessionId":session},
            "createdAt":item["startedAt"],"resolvedAt":null
        });
        let sequence = write(db, thread, None, |conn, ts, seq| {
            self.persist_item(conn, &mut item, ts, seq)?;
            persist(conn, thread, Record::Request, &mut request, ts, "", seq)
        })?;
        self.items.insert(id.into(), item);
        self.requests.insert(id.into(), request);
        Ok(sequence)
    }

    pub fn resolve(
        &mut self,
        db: &Database,
        id: &str,
        status: &str,
        cmd: Option<&Value>,
    ) -> Result<i64, String> {
        let mut item = self
            .items
            .get(id)
            .cloned()
            .ok_or("Codex request item is missing")?;
        let mut request = self
            .requests
            .get(id)
            .cloned()
            .ok_or("Codex request is missing")?;
        let thread = field(&self.run, "threadId");
        let sequence = write(db, thread, cmd, |conn, ts, seq| {
            terminalize(
                &mut item,
                if status == "resolved" {
                    "completed"
                } else {
                    "cancelled"
                },
                ts,
            );
            request["status"] = json!(status);
            request["resolvedAt"] = json!(ts);
            if let Some(cmd) = cmd {
                for field in ["decision", "answers", "feedback"] {
                    if let Some(value) = cmd.get(field) {
                        request[field] = value.clone();
                    }
                }
            }
            if status == "resolved" && field(&item, "type") == "user_input_request" {
                if let Some(answers) = cmd.and_then(|cmd| cmd.get("answers")) {
                    let question_text: serde_json::Map<String, Value> = item["questions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|question| {
                            (
                                field(question, "id").to_owned(),
                                question["question"].clone(),
                            )
                        })
                        .collect();
                    item["questionAnswer"] = json!({"requestId":id,"answers":answers,
                        "attachmentsByQuestionId":cmd.and_then(|cmd|cmd.get("attachmentsByQuestionId")).cloned().unwrap_or(json!({})),
                        "questionTextById":question_text});
                }
            }
            self.persist_item(conn, &mut item, ts, seq)?;
            persist(
                conn,
                thread,
                Record::Request,
                &mut request,
                ts,
                cmd.map(|c| field(c, "commandId")).unwrap_or(""),
                seq,
            )
        })?;
        self.items.insert(id.into(), item);
        self.requests.remove(id);
        Ok(sequence)
    }

    pub fn finish(mut self, db: &Database, status: &str) -> Result<i64, String> {
        let thread = field(&self.run, "threadId").to_owned();
        write(db, &thread, None, |conn, ts, seq| {
            for (_, mut item) in std::mem::take(&mut self.items) {
                if matches!(field(&item, "status"), "running" | "waiting" | "pending") {
                    let item_status =
                        if status == "completed" && field(&item, "status") == "waiting" {
                            "cancelled"
                        } else {
                            status
                        };
                    terminalize(&mut item, item_status, ts);
                    self.persist_item(conn, &mut item, ts, seq)?;
                }
            }
            for (_, mut request) in self.requests {
                request["status"] = json!("expired");
                request["resolvedAt"] = json!(ts);
                request["responseCapability"] =
                    json!({"type":"not_resumable","reason":"Codex turn ended"});
                persist(conn, &thread, Record::Request, &mut request, ts, "", seq)?;
            }
            for (record, value) in [
                (Record::Node, &mut self.root),
                (Record::Run, &mut self.run),
                (Record::Turn, &mut self.provider_turn),
                (Record::Attempt, &mut self.attempt),
            ] {
                terminalize(value, status, ts);
                persist(conn, &thread, record, value, ts, "", seq)?;
            }
            self.provider_thread["status"] = json!("idle");
            self.provider_thread["updatedAt"] = json!(ts);
            persist(
                conn,
                &thread,
                Record::Thread,
                &mut self.provider_thread,
                ts,
                "",
                seq,
            )
        })
    }
}
