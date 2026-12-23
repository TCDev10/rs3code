use super::Database;
use rusqlite::{params, Connection, OptionalExtension, Result};
use serde_json::{json, Value};

const DRIVER: &str = "claudeAgent";

pub(crate) struct ClaudeRun {
    pub thread: String,
    pub run: String,
    pub ordinal: i64,
    pub node: String,
    pub provider: String,
    pub session: String,
    pub turn: String,
    pub opened_at: String,
}

impl ClaudeRun {
    pub fn provider_thread(&self, native: &str) -> String {
        format!("provider-thread:claude:{}:{native}", self.thread)
    }

    pub fn item(&self, id: &str, native: Option<&str>, status: &str, fields: Value) -> Value {
        let now = crate::threads::now();
        let mut item = json!({"id":id,"threadId":self.thread,"runId":self.run,"nodeId":self.node,
            "providerThreadId":native.map(|id| self.provider_thread(id)),
            "providerTurnId":native.map(|_| &self.turn),"nativeItemRef":null,"parentItemId":null,
            "status":status,"title":null,"startedAt":now,"completedAt":
                if matches!(status,"running" | "waiting") { None } else { Some(&now) },"updatedAt":now});
        item.as_object_mut().unwrap().extend(
            fields
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        item
    }
}

fn capabilities() -> Value {
    json!({
        "sessions":{"supportsMultipleProviderThreadsPerSession":false,"supportsModelSwitchInSession":false,
          "supportsProviderSwitchingViaHandoff":false,"supportsRuntimeModeSwitchInSession":false,"pendingRequestsSurviveRestart":false},
        "threads":{"canCreateEmptyThread":false,"canReadThreadSnapshot":false,"canRollbackThread":false,"canForkThread":false,
          "canForkFromTurn":false,"canForkFromSubagentThread":false,"exposesNativeThreadId":true},
        "turns":{"exposesNativeTurnId":false,"emitsTurnStarted":true,"emitsTurnCompleted":true,"supportsInterrupt":true,
          "supportsActiveSteering":true,"supportsSteeringByInterruptRestart":true,"supportsQueuedMessages":true,"terminalStatusQuality":"strong"},
        "streaming":{"streamsAssistantText":true,"streamsReasoning":true,"streamsToolOutput":true,
          "streamsPlanText":false,"emitsMessageCompleted":true},
        "tools":{"exposesToolItemIds":true,"emitsToolStarted":true,"emitsToolCompleted":true,"emitsToolOutput":true,
          "supportsMcpTools":true,"supportsDynamicToolCallbacks":false},
        "approvals":{"supportsCommandApproval":true,"supportsFileReadApproval":true,"supportsFileChangeApproval":true,
          "supportsApplyPatchApproval":false,"approvalsHaveNativeRequestIds":true,"approvalCallbacksAreLiveOnly":true,"approvalsCanOriginateFromSubagents":true},
        "planning":{"emitsPlanUpdated":true,"emitsTodoList":false,"emitsProposedPlan":true,"supportsStructuredQuestions":true,"planDeltasHaveItemIds":false},
        "subagents":{"supportsSubagents":true,"exposesSubagentThreadIds":false,"emitsSubagentLifecycle":true,
          "canWaitForSubagents":true,"canCloseSubagents":true,"canForkSubagentThread":false},
        "context":{"acceptsSystemContext":false,"acceptsDeveloperContext":false,"acceptsSyntheticUserContext":false,
          "canGenerateSummaries":false,"canConsumeHandoffSummaries":false,"supportsDeltaHandoff":false,
          "supportsFullThreadHandoff":false,"maxRecommendedHandoffChars":null},
        "checkpointing":{"appCanCheckpointFilesystem":false,"supportsNestedCheckpointScopes":false,
          "providerCanRollbackConversation":false,"providerRollbackReturnsSnapshot":false,"providerCanReadConversationSnapshot":false},
        "identity":{"nativeThreadIds":"strong","nativeTurnIds":"none","nativeItemIds":"strong","nativeRequestIds":"strong"},
        "runtimePolicy":{"enforcement":"native"}
    })
}

fn item(conn: &Connection, run: &ClaudeRun, item: &mut Value) -> Result<()> {
    let id = item["id"].as_str().unwrap_or_default().to_owned();
    let existing: Option<(i64, String)> = conn.query_row(
        "SELECT ordinal, json_extract(payload_json,'$.startedAt') FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
        [&id], |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?;
    let ordinal = if let Some((ordinal, started)) = existing {
        item["startedAt"] = json!(started);
        ordinal
    } else {
        Database::next_turn_ordinal(conn, &run.thread)
    };
    item["ordinal"] = json!(ordinal);
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, node_id, ordinal, type, status, updated_at, payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![id,run.thread,run.run,run.node,ordinal,item["type"].as_str(),item["status"].as_str(),item["updatedAt"].as_str(),item.to_string()],
    )?;
    conn.execute("INSERT OR IGNORE INTO orchestration_v2_turn_item_positions (thread_id,turn_item_id,ordinal) VALUES (?1,?2,?3)", params![run.thread,id,ordinal])?;
    Database::append_thread_event(
        conn,
        &run.thread,
        "turn-item.updated",
        "",
        item["updatedAt"].as_str().unwrap_or_default(),
        item,
    )?;
    Ok(())
}

impl Database {
    pub(crate) fn claude_recover(&self) -> Result<()> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json=json_set(payload_json,'$.pendingRuntimeRequest',NULL)
             WHERE json_extract(payload_json,'$.pendingRuntimeRequest.id') LIKE 'claude-request:%'",
            [],
        )?;
        tx.execute(
            "UPDATE orchestration_v2_projection_runtime_requests
             SET status='cancelled',resolved_at=?1,payload_json=json_set(payload_json,'$.status','cancelled','$.resolvedAt',?1)
             WHERE status='pending' AND runtime_request_id LIKE 'claude-request:%'", [&now],
        )?;
        tx.execute(
            "UPDATE orchestration_v2_projection_turn_items
             SET status='interrupted',updated_at=?1,payload_json=json_set(payload_json,'$.status','interrupted','$.updatedAt',?1,'$.completedAt',?1)
             WHERE status IN ('running','waiting') AND (turn_item_id LIKE 'claude-%' OR turn_item_id LIKE 'item:claude-request:%')", [&now],
        )?;
        tx.execute(
            "UPDATE orchestration_v2_projection_messages SET streaming=0, updated_at=?1,
             payload_json=json_set(payload_json,'$.streaming',json('false'),'$.updatedAt',?1)
             WHERE streaming=1 AND message_id LIKE 'message:claude-assistant_message:%'",
            [&now],
        )?;
        tx.execute(
            "UPDATE orchestration_v2_projection_turn_items SET payload_json=json_set(payload_json,'$.streaming',json('false'))
             WHERE turn_item_id LIKE 'claude-assistant_message:%' OR turn_item_id LIKE 'claude-reasoning:%'", [],
        )?;
        for (table, condition) in [
            ("nodes","run_id IN (SELECT run_id FROM orchestration_v2_projection_runs WHERE json_extract(payload_json,'$.rs3ClaudeRun')=1)"),
            ("provider_turns","provider_turn_id LIKE 'claude-turn:%'"),
            ("runs","json_extract(payload_json,'$.rs3ClaudeRun')=1"),
        ] {
            tx.execute(&format!("UPDATE orchestration_v2_projection_{table}
             SET status='interrupted',completed_at=?1,payload_json=json_set(payload_json,'$.status','interrupted','$.completedAt',?1)
             WHERE status IN ('running','waiting','starting','preparing') AND ({condition})"),[&now])?;
        }
        tx.execute(
            "UPDATE orchestration_v2_projection_provider_threads SET status='idle',updated_at=?1,provider_session_id=NULL,
             payload_json=json_set(payload_json,'$.status','idle','$.providerSessionId',NULL,'$.updatedAt',?1)
             WHERE provider_session_id LIKE 'claude-session:%'", [&now],
        )?;
        tx.execute(
            "UPDATE orchestration_v2_projection_provider_sessions SET status='stopped',updated_at=?1,
             payload_json=json_set(payload_json,'$.status','stopped','$.updatedAt',?1)
             WHERE provider_session_id LIKE 'claude-session:%' AND status IN ('starting','running','ready','waiting')", [&now],
        )?;
        tx.commit()
    }

    pub(crate) fn claude_message_run(
        &self,
        thread: &str,
        message: &str,
    ) -> Option<(i64, i64, String)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT (SELECT COALESCE(MAX(sequence),0) FROM orchestration_events),r.ordinal,r.run_id
             FROM orchestration_v2_projection_messages m JOIN orchestration_v2_projection_runs r ON r.run_id=m.run_id
             WHERE m.thread_id=?1 AND m.message_id=?2 AND m.role='user' AND r.provider='claudeAgent'",
            params![thread,message], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).ok()
    }

    pub(crate) fn claude_resume(
        &self,
        thread: &str,
        instance: &str,
        fingerprint: &str,
    ) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        let (native, scope): (String, Option<String>) = conn.query_row(
            "SELECT json_extract(p.payload_json,'$.nativeThreadRef.nativeId'),json_extract(p.payload_json,'$.nativeThreadRef.fingerprint')
             FROM orchestration_v2_projection_threads t JOIN orchestration_v2_projection_provider_threads p ON t.active_provider_thread_id=p.provider_thread_id
             WHERE t.thread_id=?1 AND p.provider_instance_id=?2 AND p.driver='claudeAgent'
             AND p.status NOT IN ('closed','archived','error')",
            params![thread,instance], |r| Ok((r.get(0)?,r.get(1)?)),
        ).ok()?;
        if uuid::Uuid::parse_str(&native).is_err()
            || scope
                .as_deref()
                .is_some_and(|s| s.starts_with("rs3:") && s != fingerprint)
        {
            return None;
        }
        Some(native)
    }

    pub(crate) fn claude_attach(
        &self,
        run: &ClaudeRun,
        native: &str,
        fingerprint: &str,
        cwd: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let provider_thread = run.provider_thread(native);
        let reference = json!({"driver":DRIVER,"nativeId":native,"strength":"strong","fingerprint":fingerprint});
        let previous: Option<(Option<i64>, String)> = tx.query_row(
            "SELECT first_run_ordinal, json_extract(payload_json,'$.createdAt') FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",
            [&provider_thread], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
        let (first, created) =
            previous.unwrap_or_else(|| (Some(run.ordinal), run.opened_at.clone()));
        let thread = json!({"id":provider_thread,"driver":DRIVER,"providerInstanceId":run.provider,
            "providerSessionId":run.session,"appThreadId":run.thread,"ownerNodeId":null,
            "nativeThreadRef":reference,"nativeConversationHeadRef":null,"status":"active","firstRunOrdinal":first,
            "lastRunOrdinal":run.ordinal,"handoffIds":[],"forkedFrom":null,"createdAt":created,"updatedAt":run.opened_at});
        tx.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_provider_threads (provider_thread_id,thread_id,provider,provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json,driver,provider_instance_id)
             VALUES (?1,?2,?3,?4,'active',?5,?6,?7,?8,?3,?9)",
            params![provider_thread,run.thread,DRIVER,run.session,first,run.ordinal,run.opened_at,thread.to_string(),run.provider],
        )?;
        let session = json!({"id":run.session,"driver":DRIVER,"providerInstanceId":run.provider,"status":"running",
            "cwd":cwd,"model":model,"capabilities":capabilities(),"createdAt":run.opened_at,"updatedAt":run.opened_at,"lastError":null});
        tx.execute(
            "INSERT INTO orchestration_v2_projection_provider_sessions (provider_session_id,thread_id,provider,status,model,updated_at,payload_json,driver,provider_instance_id)
             VALUES (?1,?2,?3,'running',?4,?5,?6,?3,?7)",
            params![run.session,run.thread,DRIVER,model,run.opened_at,session.to_string(),run.provider],
        )?;
        tx.execute("INSERT INTO orchestration_v2_projection_provider_session_bindings (provider_session_id,thread_id) VALUES (?1,?2)",params![run.session,run.thread])?;
        let turn = json!({"id":run.turn,"providerThreadId":provider_thread,"nodeId":run.node,"runAttemptId":null,
            "nativeTurnRef":null,"nativeThreadRef":reference,"ordinal":run.ordinal,"status":"running",
            "startedAt":run.opened_at,"completedAt":null});
        tx.execute(
            "INSERT INTO orchestration_v2_projection_provider_turns (provider_turn_id,thread_id,provider_thread_id,node_id,ordinal,status,started_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,'running',?6,?7)",
            params![run.turn,run.thread,provider_thread,run.node,run.ordinal,run.opened_at,turn.to_string()],
        )?;
        tx.execute("UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?2,payload_json=json_set(payload_json,'$.activeProviderThreadId',?2) WHERE thread_id=?1",params![run.thread,provider_thread])?;
        tx.execute("UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.providerThreadId',?2) WHERE run_id=?1",params![run.run,provider_thread])?;
        tx.execute("UPDATE orchestration_v2_projection_nodes SET payload_json=json_set(payload_json,'$.providerThreadId',?2,'$.providerTurnId',?3) WHERE node_id=?1",params![run.node,provider_thread,run.turn])?;
        Self::append_thread_event(
            &tx,
            &run.thread,
            "provider-session.attached",
            "",
            &run.opened_at,
            &session,
        )?;
        Self::append_thread_event(
            &tx,
            &run.thread,
            "provider-thread.updated",
            "",
            &run.opened_at,
            &thread,
        )?;
        Self::append_thread_event(
            &tx,
            &run.thread,
            "provider-turn.updated",
            "",
            &run.opened_at,
            &turn,
        )?;
        tx.commit()
    }

    pub(crate) fn claude_item(&self, run: &ClaudeRun, mut value: Value) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        item(&tx, run, &mut value)?;
        if value["type"] == "assistant_message" {
            let time = value["updatedAt"].as_str().unwrap_or_default();
            let message = json!({"id":value["messageId"],"threadId":run.thread,"runId":run.run,"nodeId":run.node,
                "role":"assistant","text":value["text"],"attachments":[],"streaming":value["streaming"],
                "createdBy":"agent","creationSource":"provider","createdAt":value["startedAt"],"updatedAt":time});
            tx.execute(
                "INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
                 VALUES (?1,?2,?3,?4,'assistant',?5,?6,?7,?8) ON CONFLICT(message_id) DO UPDATE SET streaming=excluded.streaming,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
                params![value["messageId"].as_str(),run.thread,run.run,run.node,value["streaming"].as_bool(),value["startedAt"].as_str(),time,message.to_string()],
            )?;
            Self::append_thread_event(&tx, &run.thread, "message.updated", "", time, &message)?;
        }
        tx.commit()
    }

    pub(crate) fn claude_request(
        &self,
        run: &ClaudeRun,
        request: &Value,
        mut card: Value,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        item(&tx, run, &mut card)?;
        let time = card["updatedAt"].as_str().unwrap_or_default();
        tx.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id,thread_id,node_id,provider_turn_id,kind,status,created_at,resolved_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(runtime_request_id) DO UPDATE SET status=excluded.status,resolved_at=excluded.resolved_at,payload_json=excluded.payload_json",
            params![request["id"].as_str(),run.thread,run.node,request["providerTurnId"].as_str(),request["kind"].as_str(),
                request["status"].as_str(),request["createdAt"].as_str(),request["resolvedAt"].as_str(),request.to_string()],
        )?;
        let summary: Option<String> = tx.query_row(
            "SELECT json_object('id',runtime_request_id,'kind',kind,'createdAt',created_at) FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id=?1 AND status='pending' ORDER BY created_at LIMIT 1",[&run.thread],|r| r.get(0),
        ).optional()?;
        tx.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.pendingRuntimeRequest',json(?2)) WHERE thread_id=?1",params![run.thread,summary])?;
        Self::append_thread_event(
            &tx,
            &run.thread,
            "runtime-request.updated",
            "",
            time,
            request,
        )?;
        tx.commit()
    }

    pub(crate) fn claude_finish(
        &self,
        run: &ClaudeRun,
        status: &str,
        error: Option<&str>,
        failure_class: Option<&str>,
        forget_native: Option<&str>,
    ) -> Result<()> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (table, id, key) in [
            ("runs", run.run.as_str(), "run_id"),
            ("nodes", &run.node, "node_id"),
            ("provider_turns", &run.turn, "provider_turn_id"),
        ] {
            tx.execute(&format!("UPDATE orchestration_v2_projection_{table} SET status=?2,completed_at=?3,
                payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3) WHERE {key}=?1"),params![id,status,now])?;
        }
        if let Some(error) = error {
            let fields = if let Some(class) = failure_class {
                json!({"type":"error","failure":{"class":class,"message":error,"code":null,"retryable":null}})
            } else {
                json!({"type":"system_notice","level":"error","message":error})
            };
            item(
                &tx,
                run,
                &mut run.item(&format!("notice:{}", run.run), None, "completed", fields),
            )?;
        }
        let session_status = if status == "failed" {
            "error"
        } else {
            "stopped"
        };
        tx.execute(
            "UPDATE orchestration_v2_projection_provider_sessions SET status=?2,updated_at=?3,
            payload_json=json_set(payload_json,'$.status',?2,'$.updatedAt',?3,'$.lastError',?4)
            WHERE provider_session_id=?1",
            params![run.session, session_status, now, error],
        )?;
        tx.execute("UPDATE orchestration_v2_projection_provider_threads SET status='idle',updated_at=?2,provider_session_id=NULL,
            payload_json=json_set(payload_json,'$.status','idle','$.updatedAt',?2,'$.providerSessionId',NULL)
            WHERE provider_session_id=?1",params![run.session,now])?;
        if let Some(native) = forget_native {
            tx.execute("UPDATE orchestration_v2_projection_provider_threads SET status='error',payload_json=json_set(payload_json,'$.status','error')
                WHERE thread_id=?1 AND driver='claudeAgent' AND provider_instance_id=?2 AND json_extract(payload_json,'$.nativeThreadRef.nativeId')=?3",
                params![run.thread,run.provider,native])?;
        }
        tx.execute("INSERT OR REPLACE INTO orchestration_v2_projection_turn_item_counts (thread_id,run_key,item_count)
            SELECT ?1,?2,COUNT(*) FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND run_id=?2", params![run.thread,run.run])?;
        tx.execute("UPDATE orchestration_v2_projection_threads SET updated_at=?2,payload_json=json_set(payload_json,'$.updatedAt',?2) WHERE thread_id=?1",params![run.thread,now])?;
        let payload: String = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [&run.run],
            |r| r.get(0),
        )?;
        if let Ok(value) = serde_json::from_str::<Value>(&payload) {
            Self::append_thread_event(&tx, &run.thread, "run.updated", "", &now, &value)?;
        }
        tx.commit()
    }
}

impl Database {
    pub(crate) fn claude_queue_positions(
        &self,
        thread: &str,
        ids: &[&str],
        held: bool,
    ) -> Result<()> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (index, id) in ids.iter().enumerate() {
            tx.execute("UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.queuePosition',?3,'$.queueHeld',json(?4))
                WHERE thread_id=?1 AND run_id=?2 AND status='queued'",params![thread,id,index+1,if held {"true"} else {"false"}])?;
        }
        tx.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.queueHeld',json(?2))
            WHERE thread_id=?1",params![thread,if held {"true"} else {"false"}])?;
        Self::append_thread_event(
            &tx,
            thread,
            "thread.queue-updated",
            "",
            &now,
            &json!({"held":held,"runIds":ids}),
        )?;
        tx.commit()
    }

    pub(crate) fn claude_queue_status(&self, thread: &str, run: &str, status: &str) -> Result<()> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let running = status == "running";
        let changed=tx.execute("UPDATE orchestration_v2_projection_runs SET status=?3,completed_at=?4,
            payload_json=json_set(payload_json,'$.status',?3,'$.queuePosition',NULL,'$.queueHeld',json('false'),'$.completedAt',?4,'$.startedAt',?5)
            WHERE thread_id=?1 AND run_id=?2 AND status='queued'",
            params![thread,run,status,(!running).then_some(&now),running.then_some(&now)])?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "UPDATE orchestration_v2_projection_nodes SET status=?3,started_at=?5,completed_at=?4,
            payload_json=json_set(payload_json,'$.status',?3,'$.completedAt',?4,'$.startedAt',?5)
            WHERE thread_id=?1 AND run_id=?2",
            params![
                thread,
                run,
                status,
                (!running).then_some(&now),
                running.then_some(&now)
            ],
        )?;
        let payload = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [run],
            |r| r.get::<_, String>(0),
        )?;
        let value = serde_json::from_str(&payload).unwrap_or_default();
        Self::append_thread_event(&tx, thread, "run.updated", "", &now, &value)?;
        tx.commit()
    }

    pub(crate) fn claude_queue_edit(
        &self,
        thread: &str,
        run: &str,
        text: &str,
        attachments: &Value,
        model: &Value,
    ) -> Result<()> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let changed=tx.execute("UPDATE orchestration_v2_projection_runs SET provider_instance_id=?3,
            payload_json=json_set(payload_json,'$.modelSelection',json(?4),'$.providerInstanceId',?3)
            WHERE thread_id=?1 AND run_id=?2 AND status='queued'",params![thread,run,model["instanceId"].as_str(),model.to_string()])?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        for (table, condition) in [
            ("messages", "role='user'"),
            ("turn_items", "type='user_message'"),
        ] {
            tx.execute(&format!("UPDATE orchestration_v2_projection_{table} SET updated_at=?3,
                payload_json=json_set(payload_json,'$.updatedAt',?3,'$.text',?4,'$.attachments',json(?5))
                WHERE thread_id=?1 AND run_id=?2 AND {condition}"),params![thread,run,now,text,attachments.to_string()])?;
        }
        let payload=tx.query_row("SELECT payload_json FROM orchestration_v2_projection_messages WHERE run_id=?1 AND role='user'",[run],|r|r.get::<_,String>(0))?;
        Self::append_thread_event(
            &tx,
            thread,
            "message.updated",
            "",
            &now,
            &serde_json::from_str(&payload).unwrap_or_default(),
        )?;
        tx.commit()
    }

    pub(crate) fn claude_steer(
        &self,
        thread: &str,
        run: &str,
        id: &str,
        text: &str,
        attachments: &Value,
        command: &str,
    ) -> Result<(i64, i64, String)> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (node,ordinal,provider,provider_thread):(String,i64,String,Option<String>)=tx.query_row(
            "SELECT json_extract(payload_json,'$.rootNodeId'),ordinal,provider_instance_id,json_extract(payload_json,'$.providerThreadId')
            FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2 AND status IN ('running','waiting')",
            params![thread,run],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        let message = json!({"id":id,"threadId":thread,"runId":run,"nodeId":node,"role":"user","createdBy":"user",
            "creationSource":"web","text":text,"attachments":attachments,"streaming":false,"createdAt":now,"updatedAt":now});
        tx.execute("INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
            VALUES (?1,?2,?3,?4,'user',0,?5,?5,?6)",params![id,thread,run,node,now,message.to_string()])?;
        let context = ClaudeRun {
            thread: thread.into(),
            run: run.into(),
            ordinal,
            node,
            provider,
            session: String::new(),
            turn: format!("claude-turn:{run}"),
            opened_at: now.clone(),
        };
        let mut card=context.item(&format!("turn-item:message:{id}"),None,"completed",json!({"type":"user_message","messageId":id,
            "inputIntent":"steer","text":text,"attachments":attachments,"createdBy":"user","creationSource":"web"}));
        card["providerThreadId"] = json!(provider_thread);
        item(&tx, &context, &mut card)?;
        let sequence =
            Self::append_thread_event(&tx, thread, "message.updated", command, &now, &message)?;
        tx.commit()?;
        Ok((sequence, ordinal, run.into()))
    }

    pub(crate) fn claude_promote(
        &self,
        thread: &str,
        run: &str,
        target: &str,
    ) -> Result<(String, String, Value)> {
        let now = crate::threads::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (id,text,attachments):(String,String,String)=tx.query_row(
            "SELECT message_id,json_extract(payload_json,'$.text'),json_extract(payload_json,'$.attachments')
            FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND run_id=?2 AND role='user'",
            params![thread,run],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let node:String=tx.query_row(
            "SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2 AND status IN ('running','waiting')",
            params![thread,target],|r|r.get(0))?;
        for table in ["messages", "turn_items"] {
            let item_edit = if table == "turn_items" {
                ",'$.inputIntent','promoted_queued_to_steer'"
            } else {
                ""
            };
            tx.execute(&format!("UPDATE orchestration_v2_projection_{table} SET run_id=?3,node_id=?4,updated_at=?5,
                payload_json=json_set(payload_json,'$.runId',?3,'$.nodeId',?4,'$.updatedAt',?5{item_edit}) WHERE thread_id=?1 AND run_id=?2"),
                params![thread,run,target,node,now])?;
        }
        tx.execute("UPDATE orchestration_v2_projection_runs SET status='cancelled',completed_at=?3,
            payload_json=json_set(payload_json,'$.status','cancelled','$.completedAt',?3,'$.queuePosition',NULL) WHERE thread_id=?1 AND run_id=?2 AND status='queued'",
            params![thread,run,now])?;
        tx.execute("UPDATE orchestration_v2_projection_nodes SET status='cancelled',completed_at=?3,
            payload_json=json_set(payload_json,'$.status','cancelled','$.completedAt',?3) WHERE thread_id=?1 AND run_id=?2",
            params![thread,run,now])?;
        let payload = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1",
            [&id],
            |r| r.get::<_, String>(0),
        )?;
        Self::append_thread_event(
            &tx,
            thread,
            "message.updated",
            "",
            &now,
            &serde_json::from_str(&payload).unwrap_or_default(),
        )?;
        tx.commit()?;
        Ok((
            uuid::Uuid::new_v4().to_string(),
            text,
            serde_json::from_str(&attachments).unwrap_or_default(),
        ))
    }
}

impl Database {
    pub(crate) fn claude_background(
        &self,
        run: &ClaudeRun,
        native: &str,
        tasks: &Value,
    ) -> Result<()> {
        let now = crate::threads::now();
        let id = run.provider_thread(native);
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json=json_set(payload_json,'$.pendingBackgroundTasks',json(?2),'$.updatedAt',?3)
            WHERE provider_thread_id=?1",params![id,tasks.to_string(),now])?;
        conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.pendingBackgroundTasks',json(?2))
            WHERE thread_id=?1",params![run.thread,tasks.to_string()])?;
        Self::append_thread_event(
            &conn,
            &run.thread,
            "provider-thread.background-tasks-updated",
            "",
            &now,
            tasks,
        )?;
        Ok(())
    }

    pub(crate) fn claude_wait_background(&self, run: &ClaudeRun) -> Result<()> {
        let now = crate::threads::now();
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE orchestration_v2_projection_runs SET status='waiting',payload_json=json_set(payload_json,'$.status','waiting')
            WHERE run_id=?1 AND status='running'",[&run.run])?;
        let payload = conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [&run.run],
            |r| r.get::<_, String>(0),
        )?;
        Self::append_thread_event(
            &conn,
            &run.thread,
            "run.updated",
            "",
            &now,
            &serde_json::from_str(&payload).unwrap_or_default(),
        )?;
        Ok(())
    }

    pub(crate) fn claude_subagent(
        &self,
        run: &ClaudeRun,
        native: Option<&str>,
        task: &Value,
    ) -> Result<()> {
        let id = task["id"].as_str().unwrap_or_default();
        let now = task["updatedAt"].as_str().unwrap_or_default();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("INSERT INTO orchestration_v2_projection_subagents
            (subagent_id,thread_id,run_id,parent_node_id,provider,provider_thread_id,origin,status,started_at,completed_at,updated_at,payload_json,driver,provider_instance_id)
            VALUES (?1,?2,?3,?4,?5,?6,'provider_native',?7,?8,?9,?10,?11,?5,?12)
            ON CONFLICT(subagent_id) DO UPDATE SET status=excluded.status,completed_at=excluded.completed_at,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
            params![id,run.thread,run.run,task["parentNodeId"].as_str(),DRIVER,task["providerThreadId"].as_str(),task["status"].as_str(),
                task["startedAt"].as_str(),task["completedAt"].as_str(),now,task.to_string(),run.provider])?;
        let mut card=run.item(&format!("item:{id}"),native,task["status"].as_str().unwrap_or("running"),
            json!({"type":"subagent","subagentId":id,"origin":"provider_native","driver":DRIVER,
                "providerInstanceId":run.provider,"childThreadId":null,"prompt":task["prompt"],"title":task["title"],"result":task["result"]}));
        if let Some(progress) = task["progress"].as_str() {
            card["progress"] = json!(progress);
        }
        item(&tx, run, &mut card)?;
        Self::append_thread_event(&tx, &run.thread, "subagent.updated", "", now, task)?;
        tx.commit()
    }
}

impl Database {
    pub(crate) fn claude_queued_threads(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut statement)=conn.prepare(
            "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runs WHERE status='queued' AND json_extract(payload_json,'$.rs3ClaudeRun')=1") else { return Vec::new() };
        statement
            .query_map([], |r| r.get(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub(crate) fn claude_queued(&self, thread: &str) -> Vec<(Value, Value)> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut statement)=conn.prepare(
            "SELECT r.payload_json,m.payload_json FROM orchestration_v2_projection_runs r
            JOIN orchestration_v2_projection_messages m ON m.run_id=r.run_id AND m.role='user'
            WHERE r.thread_id=?1 AND r.status='queued' AND json_extract(r.payload_json,'$.rs3ClaudeRun')=1
            ORDER BY json_extract(r.payload_json,'$.queuePosition'),r.ordinal") else {return Vec::new();};
        let Ok(rows) = statement.query_map([thread], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) else {
            return Vec::new();
        };
        rows.flatten()
            .filter_map(|(run, message)| {
                Some((
                    serde_json::from_str(&run).ok()?,
                    serde_json::from_str(&message).ok()?,
                ))
            })
            .collect()
    }
}
