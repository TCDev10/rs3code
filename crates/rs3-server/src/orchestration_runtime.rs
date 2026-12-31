use crate::db::Database;
use crate::orchestration::{list, required};
use crate::orchestration_commands::{lookup_receipt, receipt};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

fn session_id(run: &str) -> String {
    format!("session:rs3:{run}")
}

pub(crate) fn session_started(
    state: &AppState,
    thread: &str,
    turn: &crate::threads::ProviderTurn,
) -> Result<(), String> {
    let codex = turn.driver == "codex";
    let time = now();
    let id = session_id(&turn.run);
    let mut capability = json!({
        "sessions":{"supportsMultipleProviderThreadsPerSession":false,"supportsModelSwitchInSession":false,
            "supportsProviderSwitchingViaHandoff":true,"supportsRuntimeModeSwitchInSession":false,"pendingRequestsSurviveRestart":false},
        "threads":{"canCreateEmptyThread":codex,"canReadThreadSnapshot":codex,"canRollbackThread":codex,
            "canForkThread":codex,"canForkFromTurn":codex,"canForkFromSubagentThread":false,"exposesNativeThreadId":true},
        "turns":{"exposesNativeTurnId":codex,"emitsTurnStarted":true,"emitsTurnCompleted":true,"supportsInterrupt":true,
            "supportsActiveSteering":true,"activeSteeringAcceptsAttachments":true,"supportsSteeringByInterruptRestart":true,
            "supportsQueuedMessages":true,"terminalStatusQuality":"strong"},
        "streaming":{"streamsAssistantText":false,"streamsReasoning":false,"streamsToolOutput":codex,
            "streamsPlanText":false,"emitsMessageCompleted":true},
        "tools":{"exposesToolItemIds":true,"emitsToolStarted":true,"emitsToolCompleted":true,"emitsToolOutput":true,
            "supportsMcpTools":true,"supportsDynamicToolCallbacks":false},
        "approvals":{"supportsCommandApproval":true,"supportsFileReadApproval":!codex,"supportsFileChangeApproval":true,
            "supportsApplyPatchApproval":codex,"approvalsHaveNativeRequestIds":true,"approvalCallbacksAreLiveOnly":true,
            "approvalsCanOriginateFromSubagents":true},
        "planning":{"emitsPlanUpdated":false,"emitsTodoList":false,"emitsProposedPlan":false,"supportsStructuredQuestions":true,
            "planDeltasHaveItemIds":false},
        "subagents":{"supportsSubagents":!codex,"exposesSubagentThreadIds":false,"emitsSubagentLifecycle":!codex,
            "canWaitForSubagents":!codex,"canCloseSubagents":!codex,"canForkSubagentThread":false},
        "context":{"acceptsSystemContext":false,"acceptsDeveloperContext":false,"acceptsSyntheticUserContext":true,
            "canGenerateSummaries":false,"canConsumeHandoffSummaries":true,"supportsDeltaHandoff":true,
            "supportsFullThreadHandoff":true,"maxRecommendedHandoffChars":64000},
        "checkpointing":{"appCanCheckpointFilesystem":true,"supportsNestedCheckpointScopes":true,"providerCanRollbackConversation":codex,
            "providerRollbackReturnsSnapshot":false,"providerCanReadConversationSnapshot":codex},
        "identity":{"nativeThreadIds":"strong","nativeTurnIds":if codex {"strong"} else {"none"},
            "nativeItemIds":"strong","nativeRequestIds":"strong"},
        "runtimePolicy":{"enforcement":"native"},
    });
    if crate::providers::OTHER_DRIVERS.contains(&turn.driver) {
        let interactive = matches!(
            turn.driver,
            "fx" | "kiro" | "antigravity" | "acpRegistry" | "opencode" | "muse" | "pi"
        );
        let question = matches!(
            turn.driver,
            "acpRegistry" | "antigravity" | "opencode" | "muse" | "pi"
        );
        let rollback = matches!(turn.driver, "cursor" | "opencode" | "pi");
        capability["threads"]["canRollbackThread"] = json!(rollback);
        capability["checkpointing"]["providerCanRollbackConversation"] = json!(rollback);
        let native_turn = rollback || turn.driver == "muse";
        capability["turns"]["exposesNativeTurnId"] = json!(native_turn);
        capability["identity"]["nativeTurnIds"] =
            json!(if native_turn { "strong" } else { "none" });
        capability["turns"]["supportsActiveSteering"] = json!(matches!(
            turn.driver,
            "cursor" | "fx" | "opencode" | "pi" | "kiro" | "muse"
        ));
        capability["turns"]["activeSteeringAcceptsAttachments"] = json!(false);
        capability["streaming"]["streamsAssistantText"] = json!(true);
        capability["streaming"]["streamsReasoning"] = json!(true);
        capability["streaming"]["streamsToolOutput"] = json!(true);
        for field in [
            "supportsCommandApproval",
            "supportsFileReadApproval",
            "supportsFileChangeApproval",
            "approvalsHaveNativeRequestIds",
            "approvalCallbacksAreLiveOnly",
        ] {
            capability["approvals"][field] = json!(interactive);
        }
        capability["approvals"]["approvalsCanOriginateFromSubagents"] = json!(false);
        capability["planning"]["supportsStructuredQuestions"] = json!(question);
        capability["subagents"] = json!({
            "supportsSubagents": matches!(turn.driver, "fx"|"muse"|"kiro"), "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": matches!(turn.driver, "fx"|"muse"|"kiro"),
            "canWaitForSubagents": false, "canCloseSubagents": false, "canForkSubagentThread": false
        });
    }
    let row = json!({
        "id":id,"driver":turn.driver,"providerInstanceId":turn.instance,"status":"running","cwd":turn.cwd,"model":turn.model,
        "capabilities":capability,"createdAt":time,"updatedAt":time,"lastError":null,
    });
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection.transaction().map_err(sql)?;
    active_root(&tx, thread, &turn.run)?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_provider_sessions
          (provider_session_id,thread_id,provider,status,model,updated_at,payload_json,driver,provider_instance_id)
         VALUES (?1,?2,?3,'running',?4,?5,?6,?3,?7)
         ON CONFLICT(provider_session_id) DO UPDATE SET status='running',updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![id,thread,turn.driver,turn.model,time,row.to_string(),turn.instance],
    ).map_err(sql)?;
    tx.execute(
        "INSERT OR IGNORE INTO orchestration_v2_projection_provider_session_bindings (provider_session_id,thread_id)
          VALUES (?1,?2)",params![id,thread],
    ).map_err(sql)?;
    let seq =
        Database::append_thread_event(&tx, thread, "provider-session.updated", "", &time, &row)
            .map_err(sql)?;
    tx.commit().map_err(sql)?;
    drop(connection);
    publish_shell(state, thread, seq);
    publish_thread(state, thread);
    Ok(())
}

pub(crate) fn retire_session_if_unreferenced(
    tx: &Connection,
    event_thread: &str,
    session: &str,
    command: &str,
    time: &str,
) -> Result<(bool, Option<i64>), String> {
    let remaining: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id=?1",
            [session],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if remaining > 0 {
        return Ok((false, None));
    }
    let row = tx
        .query_row(
            "SELECT COALESCE(NULLIF(thread_id,''),?2), status, payload_json
             FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id=?1",
            params![session, event_thread],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((owner_thread, status, raw)) = row else {
        return Ok((true, None));
    };
    if matches!(status.as_str(), "stopped" | "error") {
        return Ok((true, None));
    }
    let Ok(mut payload) = serde_json::from_str::<Value>(&raw) else {
        return Ok((true, None));
    };
    if payload["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"] == true {
        return Ok((false, None));
    }
    payload["status"] = json!("stopped");
    payload["updatedAt"] = json!(time);
    tx.execute(
        "UPDATE orchestration_v2_projection_provider_sessions SET status='stopped',updated_at=?2,payload_json=?3 WHERE provider_session_id=?1",
        params![session, time, payload.to_string()],
    )
    .map_err(sql)?;
    let seq = Database::append_thread_event(
        tx,
        &owner_thread,
        "provider-session.updated",
        command,
        time,
        &payload,
    )
    .map_err(sql)?;
    Ok((true, Some(seq)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionTransition {
    ApplyOnNextTurn,
    RestartSession,
    #[allow(dead_code)]
    CreateWithHandoff,
}

fn is_acp_driver(driver: &str) -> bool {
    matches!(
        driver,
        "antigravity" | "kiro" | "fx" | "grok" | "acpRegistry"
    )
}

/// Mirrors TypeScript `adapter.planSelectionTransition` (`selectionTransition.ts` and
/// `ProviderSwitchService.ts`): every non-ACP adapter returns `apply_on_next_turn`, while ACP
/// rejects model changes when the session capabilities do not expose `supportsModelSwitchInSession`.
pub(crate) fn plan_selection_transition(
    driver: Option<&str>,
    current_model_selection: &Value,
    target_model_selection: &Value,
    negotiated_capabilities: Option<&Value>,
) -> Result<SelectionTransition, String> {
    if let (Some(driver), Some(caps)) = (driver, negotiated_capabilities) {
        if is_acp_driver(driver)
            && current_model_selection["model"] != target_model_selection["model"]
            && caps["sessions"]["supportsModelSwitchInSession"] != true
        {
            return Err("The active ACP session does not expose a model-switch capability.".into());
        }
    }
    Ok(SelectionTransition::ApplyOnNextTurn)
}

/// Reads the negotiated capabilities JSON of the thread's current provider session for
/// `instance_id` (preferring a live session, else the most recently updated session), matching
/// `ProviderSwitchService.ts`.
pub(crate) fn current_session_capabilities(
    tx: &Connection,
    thread_id: &str,
    instance_id: &str,
) -> Result<Option<Value>, String> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT s.payload_json
             FROM orchestration_v2_projection_provider_session_bindings b
             JOIN orchestration_v2_projection_provider_sessions s
               ON s.provider_session_id = b.provider_session_id
             WHERE b.thread_id = ?1
               AND COALESCE(NULLIF(s.provider_instance_id, ''), s.provider) = ?2
             ORDER BY CASE WHEN s.status NOT IN ('stopped', 'error') THEN 0 ELSE 1 END,
                      s.updated_at DESC
             LIMIT 1",
            params![thread_id, instance_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    Ok(raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|payload| {
            let caps = &payload["capabilities"];
            caps.is_object().then(|| caps.clone())
        }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionTransition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume,
    CreateWithHandoff,
}

pub(crate) struct TransitionEndpoint<'a> {
    pub(crate) driver: &'a str,
    pub(crate) continuation_key: &'a str,
    pub(crate) instance_id: &'a str,
    pub(crate) model_selection: &'a Value,
    pub(crate) runtime_mode: &'a str,
    pub(crate) workspace: &'a str,
}

pub(crate) fn decide_session_transition(
    current: Option<TransitionEndpoint<'_>>,
    target: TransitionEndpoint<'_>,
    selection_transition: Option<SelectionTransition>,
) -> SessionTransition {
    let Some(current) = current else {
        return SessionTransition::CreateWithHandoff;
    };
    if current.driver != target.driver || current.continuation_key != target.continuation_key {
        return SessionTransition::CreateWithHandoff;
    }
    let instance_changed = current.instance_id != target.instance_id;
    let runtime_changed = current.runtime_mode != target.runtime_mode;
    let workspace_changed = current.workspace != target.workspace;
    let selection_changed = current.model_selection != target.model_selection;
    if selection_changed
        && !instance_changed
        && matches!(
            selection_transition,
            Some(SelectionTransition::CreateWithHandoff)
        )
    {
        return SessionTransition::CreateWithHandoff;
    }
    if instance_changed || runtime_changed || workspace_changed {
        return SessionTransition::RestartAndResume;
    }
    if selection_changed {
        return match selection_transition {
            Some(SelectionTransition::RestartSession) => SessionTransition::RestartAndResume,
            _ => SessionTransition::SwitchModelInSession,
        };
    }
    SessionTransition::Reuse
}

pub(crate) struct SessionSwitch<'a> {
    pub(crate) thread: &'a str,
    pub(crate) current_instance: &'a str,
    pub(crate) target_instance: &'a str,
    pub(crate) active_provider_thread_id: Option<&'a str>,
    pub(crate) current_model_selection: &'a Value,
    pub(crate) target_model_selection: &'a Value,
    pub(crate) current_runtime_mode: &'a str,
    pub(crate) target_runtime_mode: &'a str,
    pub(crate) current_workspace: &'a str,
    pub(crate) target_workspace: &'a str,
    pub(crate) current_driver: Option<&'a str>,
    pub(crate) target_driver: Option<&'a str>,
    pub(crate) current_continuation_key: Option<&'a str>,
    pub(crate) target_continuation_key: Option<&'a str>,
    pub(crate) selection_transition: Option<SelectionTransition>,
    pub(crate) reason: &'a str,
    pub(crate) command: &'a str,
    pub(crate) time: &'a str,
}

fn home_dir() -> std::path::PathBuf {
    #[cfg(windows)]
    let var = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let var = std::env::var_os("HOME");
    var.map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn expand_home_path(value: &str, home: &std::path::Path) -> std::path::PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(tail) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home.join(tail);
    }
    std::path::PathBuf::from(value)
}

fn resolve_path(path: &std::path::Path) -> std::path::PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn instance_env_var(
    entry: &Value,
    name: &str,
    expand_tilde: bool,
    home: &std::path::Path,
) -> Option<String> {
    if let Some(vars) = entry["environment"].as_array() {
        let mut found: Option<Option<String>> = None;
        for var in vars {
            let Some(var_name) = var["name"].as_str().map(str::trim) else {
                continue;
            };
            let matches = if cfg!(windows) {
                var_name.eq_ignore_ascii_case(name)
            } else {
                var_name == name
            };
            if matches {
                let value = if var["secret"].is_null() && var["valueRedacted"] != true {
                    var["value"].as_str().map(|raw| {
                        if expand_tilde {
                            expand_home_path(raw, home).to_string_lossy().into_owned()
                        } else {
                            raw.to_owned()
                        }
                    })
                } else {
                    None
                };
                found = Some(value);
            }
        }
        if let Some(value) = found {
            return value;
        }
    }
    std::env::var(name).ok()
}

pub(crate) fn instance_driver_from_settings(settings: &Value, instance_id: &str) -> Option<String> {
    if let Some(driver) = settings["providerInstances"][instance_id]["driver"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(driver.to_owned());
    }
    match instance_id {
        "codex" => Some("codex".to_owned()),
        "claudeAgent" => Some("claudeAgent".to_owned()),
        _ => None,
    }
}

pub(crate) fn provider_continuation_key(
    settings: &Value,
    instance_id: &str,
    driver: &str,
) -> String {
    let entry = &settings["providerInstances"][instance_id];
    let config_home = entry["config"]["homePath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match driver {
        "codex" => {
            let home = home_dir();
            let expanded = if let Some(value) = config_home {
                expand_home_path(value, &home)
            } else if let Some(env_home) = instance_env_var(entry, "CODEX_HOME", true, &home)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                expand_home_path(&env_home, &home)
            } else {
                home.join(".codex")
            };
            format!("codex:home:{}", resolve_path(&expanded).display())
        }
        "claudeAgent" => {
            let home = home_dir();
            let expanded = if let Some(value) = config_home {
                expand_home_path(value, &home)
            } else if let Some(env_home) = instance_env_var(entry, "CLAUDE_CONFIG_DIR", true, &home)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                std::path::PathBuf::from(env_home)
            } else {
                home.join(".claude")
            };
            let resolved = resolve_path(&expanded);
            let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved);
            format!("claude:home:{}", canonical.display())
        }
        _ => format!("{driver}:instance:{instance_id}"),
    }
}

pub(crate) fn instance_driver(
    tx: &Connection,
    instance_id: &str,
) -> Result<Option<String>, String> {
    let from_session = tx
        .query_row(
            "SELECT COALESCE(NULLIF(driver, ''), NULLIF(provider, ''))
             FROM orchestration_v2_projection_provider_sessions
             WHERE provider_instance_id = ?1
               AND COALESCE(NULLIF(driver, ''), NULLIF(provider, '')) IS NOT NULL
             ORDER BY updated_at DESC, provider_session_id DESC
             LIMIT 1",
            [instance_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?;
    if from_session.is_some() {
        return Ok(from_session);
    }
    tx.query_row(
        "SELECT COALESCE(NULLIF(driver, ''), NULLIF(provider, ''))
         FROM orchestration_v2_projection_provider_threads
         WHERE provider_instance_id = ?1
           AND COALESCE(NULLIF(driver, ''), NULLIF(provider, '')) IS NOT NULL
         ORDER BY updated_at DESC, provider_thread_id DESC
         LIMIT 1",
        [instance_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(sql)
}

pub(crate) fn plan_replaced_sessions(
    tx: &Connection,
    switch: &SessionSwitch<'_>,
) -> Result<(SessionTransition, Vec<String>), String> {
    let current_session = tx
        .query_row(
            "SELECT s.provider_session_id, COALESCE(NULLIF(s.driver, ''), NULLIF(s.provider, ''))
             FROM orchestration_v2_projection_provider_session_bindings b
             JOIN orchestration_v2_projection_provider_sessions s
               ON s.provider_session_id = b.provider_session_id
             WHERE b.thread_id = ?1
               AND s.status NOT IN ('stopped', 'error')
               AND COALESCE(s.provider_instance_id, '') = ?2
             ORDER BY s.updated_at DESC, s.provider_session_id DESC
             LIMIT 1",
            params![switch.thread, switch.current_instance],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(sql)?;
    let current_provider_thread_driver = if let Some(active_id) = switch.active_provider_thread_id {
        tx.query_row(
            "SELECT COALESCE(NULLIF(driver, ''), NULLIF(provider, ''))
             FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1
               AND provider_thread_id = ?2
               AND COALESCE(provider_instance_id, '') = ?3
               AND json_extract(payload_json, '$.nativeThreadRef') IS NOT NULL
               AND json_type(payload_json, '$.nativeThreadRef') != 'null'",
            params![switch.thread, active_id, switch.current_instance],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(sql)?
    } else {
        None
    };

    let current_session_id = current_session.as_ref().map(|(id, _)| id.as_str());
    let current_driver = current_session
        .as_ref()
        .and_then(|(_, driver)| driver.clone())
        .or_else(|| current_provider_thread_driver.clone().flatten())
        .or_else(|| switch.current_driver.map(str::to_owned))
        .unwrap_or_default();
    let target_driver = instance_driver(tx, switch.target_instance)?
        .or_else(|| switch.target_driver.map(str::to_owned))
        .unwrap_or_default();
    let default_current_key = format!("{current_driver}:instance:{}", switch.current_instance);
    let default_target_key = format!("{target_driver}:instance:{}", switch.target_instance);
    let current_key = switch
        .current_continuation_key
        .unwrap_or(&default_current_key);
    let target_key = switch
        .target_continuation_key
        .unwrap_or(&default_target_key);

    let current_endpoint = (current_session.is_some() || current_provider_thread_driver.is_some())
        .then_some(TransitionEndpoint {
            driver: &current_driver,
            continuation_key: current_key,
            instance_id: switch.current_instance,
            model_selection: switch.current_model_selection,
            runtime_mode: switch.current_runtime_mode,
            workspace: switch.current_workspace,
        });
    let target_endpoint = TransitionEndpoint {
        driver: &target_driver,
        continuation_key: target_key,
        instance_id: switch.target_instance,
        model_selection: switch.target_model_selection,
        runtime_mode: switch.target_runtime_mode,
        workspace: switch.target_workspace,
    };

    let transition = decide_session_transition(
        current_endpoint,
        target_endpoint,
        switch.selection_transition,
    );

    let sessions: Vec<String> = match transition {
        SessionTransition::RestartAndResume => {
            current_session_id.map(str::to_owned).into_iter().collect()
        }
        SessionTransition::CreateWithHandoff => {
            let mut statement = tx
                .prepare(
                    "SELECT s.provider_session_id
                     FROM orchestration_v2_projection_provider_session_bindings b
                     JOIN orchestration_v2_projection_provider_sessions s
                       ON s.provider_session_id = b.provider_session_id
                     WHERE b.thread_id = ?1
                       AND s.status NOT IN ('stopped', 'error')
                       AND COALESCE(s.provider_instance_id, '') != ?2
                     ORDER BY s.provider_session_id",
                )
                .map_err(sql)?;
            let rows = statement
                .query_map(params![switch.thread, switch.target_instance], |row| {
                    row.get(0)
                })
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            rows
        }
        SessionTransition::Reuse | SessionTransition::SwitchModelInSession => Vec::new(),
    };

    Ok((transition, sessions))
}

pub(crate) fn detach_replaced_sessions(
    tx: &Connection,
    switch: &SessionSwitch<'_>,
) -> Result<Option<i64>, String> {
    let (_, sessions) = plan_replaced_sessions(tx, switch)?;

    let mut latest = None;
    for session in sessions {
        tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings
             WHERE provider_session_id=?1 AND thread_id=?2",
            params![session, switch.thread],
        )
        .map_err(sql)?;
        let event = json!({
            "providerSessionId": session,
            "detachedAt": switch.time,
            "reason": switch.reason,
        });
        latest = Some(
            Database::append_thread_event(
                tx,
                switch.thread,
                "provider-session.detached",
                switch.command,
                switch.time,
                &event,
            )
            .map_err(sql)?,
        );
        if let (_, Some(seq)) = retire_session_if_unreferenced(
            tx,
            switch.thread,
            &session,
            switch.command,
            switch.time,
        )? {
            latest = Some(seq);
        }
    }
    Ok(latest)
}

pub(crate) fn session_ended(state: &AppState, thread: &str, run: &str) {
    expire(state, thread, run);
    let id = session_id(run);
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let Ok(tx) = connection.transaction() else {
        return;
    };
    let raw = tx.query_row("SELECT payload_json FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id=?1",
        [&id],|row|row.get::<_,String>(0)).optional().ok().flatten();
    let Some(mut row) = raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else {
        return;
    };
    row["status"] = json!("stopped");
    row["updatedAt"] = json!(time);
    if tx.execute(
        "UPDATE orchestration_v2_projection_provider_sessions SET status='stopped',updated_at=?2,payload_json=?3 WHERE provider_session_id=?1",
        params![id,time,row.to_string()],
    ).is_err() { return; }
    if Database::append_thread_event(&tx, thread, "provider-session.updated", "", &time, &row)
        .is_err()
    {
        return;
    }
    let _ = tx.commit();
}

pub(crate) fn active_root(conn: &Connection, thread: &str, run: &str) -> Result<String, String> {
    conn.query_row(
        "SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs
          WHERE thread_id=?1 AND run_id=?2 AND status IN ('starting','running','waiting')",
        params![thread, run],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(sql)?
    .flatten()
    .ok_or_else(|| "The provider turn is no longer active".to_owned())
}

pub(crate) fn add_item(conn: &Connection, item: &Value) -> Result<(), String> {
    let thread = required(item, "threadId")?;
    let id = required(item, "id")?;
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            id,
            thread,
            item["runId"].as_str(),
            item["nodeId"].as_str(),
            item["ordinal"].as_i64(),
            item["type"].as_str(),
            item["status"].as_str(),
            item["updatedAt"].as_str(),
            item.to_string()
        ],
    )
    .map_err(sql)?;
    conn.execute(
        "INSERT INTO orchestration_v2_turn_item_positions (thread_id,turn_item_id,ordinal)
          VALUES (?1,?2,?3)",
        params![thread, id, item["ordinal"].as_i64()],
    )
    .map_err(sql)?;
    Ok(())
}

pub(crate) fn begin(
    state: &AppState,
    thread: &str,
    run: &str,
    kind: &str,
    data: &Value,
    request_id: &Value,
) -> Result<String, String> {
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let parent = active_root(&tx, thread, run)?;
    let id = format!(
        "request:rs3:{run}:{}",
        request_id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| request_id.to_string())
    );
    let node_id = format!("node:rs3:{id}");
    let item_id = format!("turn-item:rs3:{id}");
    let item_type = if kind == "user_input" {
        "user_input_request"
    } else {
        "approval_request"
    };
    let node = json!({
        "id":node_id,"threadId":thread,"runId":run,"parentNodeId":parent,"rootNodeId":parent,
        "kind":item_type,"status":"waiting","countsForRun":true,"providerThreadId":null,"providerTurnId":null,
        "nativeItemRef":null,"runtimeRequestId":id,"checkpointScopeId":null,"startedAt":time,"completedAt":null,
    });
    let request = json!({
        "id":id,"nodeId":node_id,"providerTurnId":null,"nativeRequestRef":null,"kind":kind,
        "status":"pending","responseCapability":{"type":"live","providerSessionId":session_id(run)},
        "createdAt":time,"resolvedAt":null,
    });
    let mut item = json!({
        "id":item_id,"threadId":thread,"runId":run,"nodeId":node_id,"providerThreadId":null,"providerTurnId":null,
        "nativeItemRef":null,"parentItemId":null,"ordinal":Database::next_turn_ordinal(&tx,thread),"status":"waiting",
        "title":null,"startedAt":time,"updatedAt":time,"completedAt":null,"type":item_type,"requestId":id,
    });
    if kind == "user_input" {
        let questions: Vec<_> = list(data,"questions").iter().filter_map(|question| {
            let id = question["id"].as_str()?;
            let label = question["question"].as_str()?;
            let header = question["header"].as_str().filter(|header| !header.is_empty()).unwrap_or("Question");
            let options: Vec<_> = list(question,"options").iter().filter_map(|option| {
                let label = option["label"].as_str()?;
                let description = option["description"].as_str().filter(|text| !text.is_empty()).unwrap_or(label);
                let mut row = json!({"label":label,"description":description});
                if let Some(value) = option["value"].as_str() { row["value"] = json!(value); }
                Some(row)
            }).collect();
            let mut item = json!({"id":id,"question":label,"header":header,"options":options,"allowCustomAnswer":question["isOther"] == true});
            for field in ["multiSelect","required","minSelections","maxSelections"] {
                if let Some(value) = question.get(field) { item[field] = value.clone(); }
            }
            if question["selection"]["mode"] == "multiple" { item["multiSelect"] = json!(true); }
            Some(item)
        }).collect();
        if questions.is_empty() {
            return Err("The provider request contains no questions".into());
        }
        item["questions"] = json!(questions);
    } else {
        item["requestKind"] = json!(kind);
        if let Some(options) = data.get("options").filter(|options| options.is_array()) {
            item["options"] = options.clone();
        }
        if let Some(reason) = data["reason"].as_str() {
            item["reason"] = json!(reason);
        }
        if let Some(prompt) = data["command"]
            .as_str()
            .or_else(|| data["message"].as_str())
        {
            item["prompt"] = json!(prompt);
        }
    }
    tx.execute(
        "INSERT INTO orchestration_v2_projection_nodes
         (node_id,thread_id,run_id,parent_node_id,root_node_id,kind,status,runtime_request_id,started_at,payload_json)
         VALUES (?1,?2,?3,?4,?4,?5,'waiting',?6,?7,?8)",
        params![node_id,thread,run,parent,item_type,id,time,node.to_string()],
    ).map_err(sql)?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_runtime_requests
         (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
         VALUES (?1,?2,?3,?4,'pending',?5,?6)",
        params![id, thread, node_id, kind, time, request.to_string()],
    )
    .map_err(sql)?;
    add_item(&tx, &item)?;
    Database::append_thread_event(&tx, thread, "node.updated", "", &time, &node).map_err(sql)?;
    Database::append_thread_event(&tx, thread, "turn-item.updated", "", &time, &item)
        .map_err(sql)?;
    let sequence =
        Database::append_thread_event(&tx, thread, "runtime-request.updated", "", &time, &request)
            .map_err(sql)?;
    tx.commit().map_err(sql)?;
    drop(connection);
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
    Ok(id)
}

fn close_request(
    conn: &Connection,
    thread: &str,
    request: &mut Value,
    status: &str,
    reply: &Value,
    command: &str,
    time: &str,
) -> Result<i64, String> {
    let id = required(request, "id")?.to_owned();
    let node = required(request, "nodeId")?.to_owned();
    request["status"] = json!(status);
    request["resolvedAt"] = json!(time);
    for field in ["decision", "answers", "feedback"] {
        if let Some(value) = reply.get(field) {
            request[field] = value.clone();
        }
    }
    let item_status = if status == "resolved"
        && !matches!(reply["decision"].as_str(), Some("cancel" | "decline"))
    {
        "completed"
    } else {
        "cancelled"
    };
    let changed = conn.execute(
        "UPDATE orchestration_v2_projection_runtime_requests
            SET status=?3,resolved_at=?4,payload_json=?5 WHERE runtime_request_id=?1 AND thread_id=?2 AND status='pending'",
        params![id,thread,status,time,request.to_string()],
    ).map_err(sql)?;
    if changed != 1 {
        return Err("The provider request is no longer pending".into());
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_nodes SET status=?2,completed_at=?3,
            payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3) WHERE node_id=?1",
        params![node, item_status, time],
    )
    .map_err(sql)?;
    let item: Option<String> = conn.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND node_id=?2 AND status='waiting' LIMIT 1",
        params![thread,node], |row| row.get(0),
    ).optional().map_err(sql)?;
    if let Some(item) = item {
        let mut item: Value = serde_json::from_str(&item).map_err(|error| error.to_string())?;
        item["status"] = json!(item_status);
        item["updatedAt"] = json!(time);
        item["completedAt"] = json!(time);
        if item["type"] == "user_input_request" && reply["answers"].is_object() {
            item["questionAnswer"] = json!({"requestId":id,"answers":reply["answers"],
                "attachmentsByQuestionId":reply.get("attachmentsByQuestionId").cloned().unwrap_or(json!({}))});
        }
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE turn_item_id=?1",
            params![item["id"].as_str(),item_status,time,item.to_string()],
        ).map_err(sql)?;
        Database::append_thread_event(conn, thread, "turn-item.updated", command, time, &item)
            .map_err(sql)?;
    }
    Database::append_thread_event(
        conn,
        thread,
        "runtime-request.updated",
        command,
        time,
        request,
    )
    .map_err(sql)
}

pub(crate) fn revise_approval(
    state: &AppState,
    thread: &str,
    request_id: &str,
    data: &Value,
) -> Result<(), String> {
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection.transaction().map_err(sql)?;
    let raw = tx
        .query_row(
            "SELECT i.payload_json FROM orchestration_v2_projection_turn_items i
         JOIN orchestration_v2_projection_runtime_requests r ON i.node_id=r.node_id
         WHERE r.runtime_request_id=?1 AND r.thread_id=?2 AND r.status='pending'",
            params![request_id, thread],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let mut item: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    for field in ["options", "prompt", "reason"] {
        if let Some(value) = data.get(field) {
            item[field] = value.clone();
        }
    }
    item["updatedAt"] = json!(time);
    tx.execute("UPDATE orchestration_v2_projection_turn_items SET updated_at=?2,payload_json=?3 WHERE turn_item_id=?1",
        params![item["id"].as_str(),time,item.to_string()]).map_err(sql)?;
    let sequence =
        Database::append_thread_event(&tx, thread, "turn-item.updated", "", &time, &item)
            .map_err(sql)?;
    tx.commit().map_err(sql)?;
    drop(connection);
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
    Ok(())
}

pub(crate) fn provider_closed_request(
    state: &AppState,
    thread: &str,
    id: &str,
    accepted: bool,
) -> Result<(), String> {
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection.transaction().map_err(sql)?;
    let raw = tx
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
        WHERE runtime_request_id=?1 AND thread_id=?2 AND status='pending'",
            params![id, thread],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let mut request = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let status = if accepted { "resolved" } else { "cancelled" };
    let sequence = close_request(&tx, thread, &mut request, status, &Value::Null, "", &time)?;
    tx.commit().map_err(sql)?;
    drop(connection);
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
    Ok(())
}

pub(crate) fn respond(
    state: &AppState,
    thread: &str,
    cmd: &Value,
    request: &Value,
    projection: &Value,
    control: &tokio::sync::mpsc::Sender<crate::codex_session::Control>,
) -> Result<i64, String> {
    if cmd["type"] == "thread.user-input.dismiss" {
        return Err("This question needs an answer. Answer it or stop the turn.".into());
    }
    let name = required(cmd, "type")?;
    let command = required(cmd, "commandId")?;
    let id = required(request, "id")?;
    let decision = cmd["decision"].as_str();
    if cmd.get("feedback").is_some() && request["responseCapability"]["supportsFeedback"] != true {
        return Err("The provider does not accept feedback on this request".into());
    }
    if request["kind"] == "user_input" && !matches!(decision, Some("cancel" | "decline")) {
        let item = list(projection, "turnItems")
            .iter()
            .find(|item| item["requestId"] == id)
            .ok_or("The provider questions are unavailable")?;
        for question in list(item, "questions") {
            let key = required(question, "id")?;
            if question["required"] == false && cmd["answers"][key].is_null() {
                continue;
            }
            let optional_blank =
                question["required"] == false && cmd["answers"][key].as_str() == Some("");
            let empty_multi = question["multiSelect"] == true
                && question["required"] != true
                && cmd["answers"][key].as_array().is_some_and(Vec::is_empty);
            if !optional_blank
                && !empty_multi
                && !matches!(&cmd["answers"][key], Value::String(value) if !value.trim().is_empty())
                && !matches!(&cmd["answers"][key], Value::Array(values) if !values.is_empty() && values.iter().all(Value::is_string))
            {
                return Err("Answer each question before sending".into());
            }
        }
    } else if request["kind"] != "user_input"
        && !matches!(
            decision,
            Some("accept" | "acceptForSession" | "acceptAlways" | "decline" | "cancel")
        )
    {
        return Err("Select an approval decision".into());
    }
    if request["kind"] != "user_input" && !matches!(decision, Some("decline" | "cancel")) {
        let options = list(projection, "turnItems")
            .iter()
            .find(|item| item["requestId"] == id)
            .and_then(|item| item["options"].as_array());
        if options.is_some_and(|options| {
            !options
                .iter()
                .any(|option| option["decision"].as_str() == decision)
        }) {
            return Err("Select a decision offered by the provider".into());
        }
    }
    let permit = control
        .try_reserve()
        .map_err(|_| "The provider is unavailable to receive an answer")?;
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    if let Some(sequence) = lookup_receipt(&tx, command, name, thread)? {
        return Ok(sequence);
    }
    let sequence = close_request(
        &tx,
        thread,
        &mut request.clone(),
        "resolved",
        cmd,
        command,
        &time,
    )?;
    receipt(&tx, command, name, thread, &time, sequence)?;
    tx.commit().map_err(sql)?;
    drop(connection);
    permit.send(crate::codex_session::Control::Reply {
        request_id: id.to_owned(),
        reply: cmd.clone(),
    });
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
    Ok(sequence)
}

pub(crate) fn expire(state: &AppState, thread: &str, run: &str) {
    let time = now();
    let mut connection = state.db.conn.lock().unwrap();
    let Ok(tx) = connection.transaction() else {
        return;
    };
    let requests: Vec<String> = {
        let Ok(mut statement) = tx.prepare(
            "SELECT r.payload_json FROM orchestration_v2_projection_runtime_requests r
             JOIN orchestration_v2_projection_nodes n ON n.node_id=r.node_id
             WHERE r.thread_id=?1 AND n.run_id=?2 AND r.status='pending'",
        ) else {
            return;
        };
        let Ok(rows) = statement.query_map(params![thread, run], |row| row.get(0)) else {
            return;
        };
        rows.flatten().collect()
    };
    for request in requests {
        let Ok(mut request) = serde_json::from_str(&request) else {
            continue;
        };
        if close_request(&tx, thread, &mut request, "expired", &json!({}), "", &time).is_err() {
            return;
        }
    }
    if expire_steers(&tx, thread, run, &time).is_ok() {
        let _ = tx.commit();
    }
}

pub(crate) fn record_steer(
    conn: &Connection,
    thread: &str,
    run: &str,
    cmd: &Value,
    queued: Option<&Value>,
    time: &str,
) -> Result<(i64, Value, String), String> {
    let root = active_root(conn, thread, run)?;
    let id = required(cmd, "messageId")?;
    let text = cmd["text"].as_str().ok_or("Message text is required")?;
    let item_id = format!("turn-item:message:{id}");
    let mut message = json!({
        "id":id,"threadId":thread,"runId":run,"nodeId":root,"role":"user","text":text,
        "attachments":list(cmd,"attachments"),"streaming":false,"createdAt":time,"updatedAt":time,
        "createdBy":"user","creationSource":"web",
    });
    let mut item = json!({
        "id":item_id,"threadId":thread,"runId":run,"nodeId":root,"providerThreadId":null,"providerTurnId":null,
        "nativeItemRef":null,"parentItemId":null,"ordinal":Database::next_turn_ordinal(conn,thread),"status":"pending",
        "title":null,"startedAt":time,"updatedAt":time,"completedAt":null,"type":"user_message","messageId":id,
        "text":text,"attachments":list(cmd,"attachments"),"createdBy":"user","creationSource":"web",
        "inputIntent":if queued.is_some() {"promoted_queued_to_steer"} else {"steer"},
    });
    if let Some(queued) = queued {
        let original: String = conn.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1 AND run_id=?2",
            params![id,queued["id"].as_str()],|row|row.get(0),
        ).map_err(sql)?;
        message = serde_json::from_str(&original).map_err(|error| error.to_string())?;
        message["runId"] = json!(run);
        message["nodeId"] = json!(root);
        message["updatedAt"] = json!(time);
        item["rs3PromotedRun"] = json!({"id":queued["id"],"nodeId":queued["rootNodeId"],"queuePosition":queued["queuePosition"]});
        let position: i64 = conn.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![thread,item_id], |row| row.get(0),
        ).map_err(sql)?;
        item["ordinal"] = json!(position);
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET run_id=?2,node_id=?3,status='pending',updated_at=?4,payload_json=?5
                WHERE turn_item_id=?1",
            params![item_id,run,root,time,item.to_string()],
        ).map_err(sql)?;
        conn.execute(
            "UPDATE orchestration_v2_projection_messages SET run_id=?2,node_id=?3,updated_at=?4,payload_json=?5 WHERE message_id=?1",
            params![id,run,root,time,message.to_string()],
        ).map_err(sql)?;
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='cancelled',completed_at=?2,
                payload_json=json_set(payload_json,'$.status','cancelled','$.completedAt',?2,'$.queuePosition',NULL)
                WHERE run_id=?1 AND status='queued'",
            params![queued["id"].as_str(),time],
        ).map_err(sql)?;
        conn.execute(
            "UPDATE orchestration_v2_projection_nodes SET status='cancelled',completed_at=?2,
                payload_json=json_set(payload_json,'$.status','cancelled','$.completedAt',?2) WHERE node_id=?1",
            params![queued["rootNodeId"].as_str(),time],
        ).map_err(sql)?;
    } else {
        if let Some(context) = cmd.get("context") {
            message["context"] = context.clone();
        }
        crate::orchestration_guest::transition(
            conn,
            thread,
            &message["context"]["guest"],
            true,
            time,
            required(cmd, "commandId")?,
        )?;
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages
               (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
             VALUES (?1,?2,?3,?4,'user',0,?5,?5,?6)",
            params![id,thread,run,root,time,message.to_string()],
        ).map_err(sql)?;
        add_item(conn, &item)?;
    }
    let command = required(cmd, "commandId")?;
    Database::append_thread_event(conn, thread, "message.updated", command, time, &message)
        .map_err(sql)?;
    let seq =
        Database::append_thread_event(conn, thread, "turn-item.updated", command, time, &item)
            .map_err(sql)?;
    Ok((seq, message, item_id))
}

fn settle_steer(
    conn: &Connection,
    thread: &str,
    item: &mut Value,
    accepted: bool,
    time: &str,
) -> Result<i64, String> {
    let was_pending = matches!(item["status"].as_str(), Some("pending" | "interrupted"));
    if !was_pending {
        return crate::orchestration_commands::sequence(conn).map_err(sql);
    }
    let promoted = item
        .as_object_mut()
        .and_then(|item| item.remove("rs3PromotedRun"));
    let status = if accepted { "completed" } else { "failed" };
    item["status"] = json!(status);
    item["updatedAt"] = json!(time);
    item["completedAt"] = json!(time);
    if let Some(queued) = promoted.filter(|_| !accepted) {
        let id = required(&queued, "id")?;
        let root = required(&queued, "nodeId")?;
        let message = required(item, "messageId")?;
        let restored = conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='queued',completed_at=NULL,
               payload_json=json_set(payload_json,'$.status','queued','$.queuePosition',?3,'$.completedAt',NULL)
              WHERE run_id=?1 AND thread_id=?2 AND status='cancelled'",
            params![id,thread,queued["queuePosition"].as_i64()],
        ).map_err(sql)?;
        if restored == 1 {
            conn.execute(
                "UPDATE orchestration_v2_projection_nodes SET status='pending',completed_at=NULL,
                   payload_json=json_set(payload_json,'$.status','pending','$.completedAt',NULL) WHERE node_id=?1",
                [root],
            ).map_err(sql)?;
            conn.execute(
                "UPDATE orchestration_v2_projection_messages SET run_id=?2,node_id=?3,updated_at=?4,
                   payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.updatedAt',?4)
                 WHERE message_id=?1 AND thread_id=?5",
                params![message,id,root,time,thread],
            ).map_err(sql)?;
            item["status"] = json!("completed");
            item["inputIntent"] = json!("turn_start");
            item["runId"] = json!(id);
            item["nodeId"] = json!(root);
            let raw: String = conn
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            Database::append_thread_event(
                conn,
                thread,
                "run.updated",
                "",
                time,
                &serde_json::from_str(&raw).map_err(|err| err.to_string())?,
            )
            .map_err(sql)?;
        }
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4,run_id=?5,node_id=?6
            WHERE turn_item_id=?1 AND status IN ('pending','interrupted')",
        params![item["id"].as_str(),item["status"].as_str(),time,item.to_string(),item["runId"].as_str(),item["nodeId"].as_str()],
    ).map_err(sql)?;
    Database::append_thread_event(conn, thread, "turn-item.updated", "", time, item).map_err(sql)
}

pub(crate) fn expire_steers(
    conn: &Connection,
    thread: &str,
    run: &str,
    time: &str,
) -> Result<(), String> {
    let rows = {
        let mut query=conn.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
              WHERE thread_id=?1 AND run_id=?2 AND status IN ('pending','interrupted')
                AND json_extract(payload_json,'$.inputIntent') IN ('steer','promoted_queued_to_steer')").map_err(sql)?;
        let rows = query
            .query_map(params![thread, run], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        rows
    };
    for row in rows {
        let mut item = serde_json::from_str(&row).map_err(|error| error.to_string())?;
        settle_steer(conn, thread, &mut item, false, time)?;
    }
    Ok(())
}

pub(crate) fn finish_steer(state: &AppState, thread: &str, id: &str, accepted: bool) {
    let result = || -> Result<Option<i64>, String> {
        let mut connection = state.db.conn.lock().unwrap();
        let tx = connection.transaction().map_err(sql)?;
        let raw:Option<String>=tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![thread,id],|row|row.get(0),
        ).optional().map_err(sql)?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut item = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let seq = settle_steer(&tx, thread, &mut item, accepted, &now())?;
        tx.commit().map_err(sql)?;
        Ok(Some(seq))
    };
    if let Ok(Some(sequence)) = result() {
        publish_shell(state, thread, sequence);
        publish_thread(state, thread);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_thread(db: &Database, id: &str, provider: &str, time: &str) {
        db.create_thread(
            &json!({
                "id": id,
                "projectId": "p",
                "title": id,
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "providerInstanceId": provider,
                "updatedAt": time,
            }),
            &format!("create-{id}"),
            time,
        )
        .unwrap();
    }

    fn seed_session(
        conn: &Connection,
        session_id: &str,
        owner_thread: &str,
        provider_instance: &str,
        multi_thread: bool,
        time: &str,
    ) {
        let payload = json!({
            "id": session_id,
            "driver": "codex",
            "providerInstanceId": provider_instance,
            "status": "running",
            "cwd": "/tmp",
            "model": "test",
            "capabilities": {
                "sessions": {
                    "supportsMultipleProviderThreadsPerSession": multi_thread
                }
            },
            "createdAt": time,
            "updatedAt": time,
            "lastError": null,
        });
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_sessions
               (provider_session_id, thread_id, provider, status, model, updated_at, payload_json, driver, provider_instance_id)
             VALUES (?1, ?2, 'codex', 'running', 'test', ?3, ?4, 'codex', ?5)",
            params![session_id, owner_thread, time, payload.to_string(), provider_instance],
        )
        .unwrap();
    }

    fn bind(conn: &Connection, session_id: &str, thread_id: &str) {
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_session_bindings
               (provider_session_id, thread_id)
             VALUES (?1, ?2)",
            params![session_id, thread_id],
        )
        .unwrap();
    }

    fn session_status(conn: &Connection, session_id: &str) -> String {
        conn.query_row(
            "SELECT status FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id=?1",
            [session_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn retire_session_waits_for_last_binding() {
        let db = Database::open_in_memory();
        let time = "2026-01-01T00:00:00.000Z";
        seed_thread(&db, "t1", "codex-a", time);
        seed_thread(&db, "t2", "codex-a", time);
        let mut conn = db.conn.lock().unwrap();
        seed_session(&conn, "s1", "t1", "codex-a", false, time);
        bind(&conn, "s1", "t1");
        bind(&conn, "s1", "t2");

        let tx = conn.transaction().unwrap();
        tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id='s1' AND thread_id='t1'",
            [],
        )
        .unwrap();
        let (last, seq) = retire_session_if_unreferenced(&tx, "t1", "s1", "cmd-1", time).unwrap();
        tx.commit().unwrap();
        assert!(!last);
        assert!(seq.is_none());
        assert_eq!(session_status(&conn, "s1"), "running");

        let tx = conn.transaction().unwrap();
        tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id='s1' AND thread_id='t2'",
            [],
        )
        .unwrap();
        let (last, seq) = retire_session_if_unreferenced(&tx, "t2", "s1", "cmd-2", time).unwrap();
        tx.commit().unwrap();
        assert!(last);
        assert!(seq.is_some());
        assert_eq!(session_status(&conn, "s1"), "stopped");
    }

    #[test]
    fn retire_session_skips_multi_thread_sessions() {
        let db = Database::open_in_memory();
        let time = "2026-01-01T00:00:00.000Z";
        seed_thread(&db, "t1", "codex-a", time);
        let mut conn = db.conn.lock().unwrap();
        seed_session(&conn, "s-multi", "t1", "codex-a", true, time);
        bind(&conn, "s-multi", "t1");

        let tx = conn.transaction().unwrap();
        tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id='s-multi' AND thread_id='t1'",
            [],
        )
        .unwrap();
        let (should_stop, seq) =
            retire_session_if_unreferenced(&tx, "t1", "s-multi", "cmd-1", time).unwrap();
        tx.commit().unwrap();
        assert!(!should_stop);
        assert!(seq.is_none());
        assert_eq!(session_status(&conn, "s-multi"), "running");
    }

    #[test]
    fn detach_replaced_sessions_retires_unshared_and_preserves_shared() {
        let db = Database::open_in_memory();
        let time = "2026-01-01T00:00:00.000Z";
        seed_thread(&db, "t1", "codex-a", time);
        seed_thread(&db, "t2", "codex-a", time);
        let mut conn = db.conn.lock().unwrap();
        seed_session(&conn, "s-alone", "t1", "codex-a", false, time);
        seed_session(&conn, "s-shared", "t1", "codex-a", false, time);
        seed_session(&conn, "s-keep", "t1", "codex-b", false, time);
        bind(&conn, "s-alone", "t1");
        bind(&conn, "s-shared", "t1");
        bind(&conn, "s-shared", "t2");
        bind(&conn, "s-keep", "t1");

        let current_model = json!({"instanceId":"codex-a","model":"gpt-5.1"});
        let target_model = json!({"instanceId":"codex-b","model":"gpt-5.1"});
        let tx = conn.transaction().unwrap();
        let seq = detach_replaced_sessions(
            &tx,
            &SessionSwitch {
                thread: "t1",
                current_instance: "codex-a",
                target_instance: "codex-b",
                active_provider_thread_id: None,
                current_model_selection: &current_model,
                target_model_selection: &target_model,
                current_runtime_mode: "full-access",
                target_runtime_mode: "full-access",
                current_workspace: "/repo",
                target_workspace: "/repo",
                current_driver: None,
                target_driver: None,
                current_continuation_key: Some("codex:account-1"),
                target_continuation_key: Some("codex:account-2"),
                selection_transition: None,
                reason: "Provider or model selection changed.",
                command: "switch-1",
                time,
            },
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(seq.is_some());
        assert_eq!(session_status(&conn, "s-alone"), "stopped");
        assert_eq!(session_status(&conn, "s-shared"), "running");
        assert_eq!(session_status(&conn, "s-keep"), "running");

        let t1_bindings: Vec<String> = conn
            .prepare(
                "SELECT provider_session_id FROM orchestration_v2_projection_provider_session_bindings WHERE thread_id='t1' ORDER BY provider_session_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(t1_bindings, vec!["s-keep"]);

        let t2_bindings: Vec<String> = conn
            .prepare(
                "SELECT provider_session_id FROM orchestration_v2_projection_provider_session_bindings WHERE thread_id='t2'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(t2_bindings, vec!["s-shared"]);
    }

    #[test]
    fn restart_and_resume_keeps_peer_sessions() {
        let db = Database::open_in_memory();
        let t_old = "2026-01-01T00:00:00.000Z";
        let t_new = "2026-01-01T00:00:01.000Z";
        seed_thread(&db, "t1", "codex-a", t_old);
        let mut conn = db.conn.lock().unwrap();
        seed_session(&conn, "s-peer", "t1", "codex-a", false, t_old);
        seed_session(&conn, "s-current", "t1", "codex-a", false, t_new);
        seed_session(&conn, "s-other-instance", "t1", "codex-b", false, t_old);
        bind(&conn, "s-peer", "t1");
        bind(&conn, "s-current", "t1");
        bind(&conn, "s-other-instance", "t1");

        let current_model = json!({"instanceId":"codex-a","model":"gpt-5.1"});
        let target_model = json!({"instanceId":"codex-b","model":"gpt-5.1"});
        let tx = conn.transaction().unwrap();
        let seq = detach_replaced_sessions(
            &tx,
            &SessionSwitch {
                thread: "t1",
                current_instance: "codex-a",
                target_instance: "codex-b",
                active_provider_thread_id: None,
                current_model_selection: &current_model,
                target_model_selection: &target_model,
                current_runtime_mode: "full-access",
                target_runtime_mode: "full-access",
                current_workspace: "/repo",
                target_workspace: "/repo",
                current_driver: None,
                target_driver: None,
                current_continuation_key: Some("codex:shared"),
                target_continuation_key: Some("codex:shared"),
                selection_transition: None,
                reason: "Provider switched.",
                command: "switch-restart",
                time: t_new,
            },
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(seq.is_some());
        assert_eq!(session_status(&conn, "s-current"), "stopped");
        assert_eq!(session_status(&conn, "s-peer"), "running");
        assert_eq!(session_status(&conn, "s-other-instance"), "running");

        let bindings: Vec<String> = conn
            .prepare(
                "SELECT provider_session_id FROM orchestration_v2_projection_provider_session_bindings WHERE thread_id='t1' ORDER BY provider_session_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(bindings, vec!["s-other-instance", "s-peer"]);
    }

    #[test]
    fn model_only_restart_releases_only_current_session() {
        let db = Database::open_in_memory();
        let t_old = "2026-01-01T00:00:00.000Z";
        let t_new = "2026-01-01T00:00:01.000Z";
        seed_thread(&db, "t1", "codex-a", t_old);
        let mut conn = db.conn.lock().unwrap();
        seed_session(&conn, "s-peer", "t1", "codex-a", false, t_old);
        seed_session(&conn, "s-current", "t1", "codex-a", false, t_new);
        bind(&conn, "s-peer", "t1");
        bind(&conn, "s-current", "t1");

        let current_model = json!({"instanceId":"codex-a","model":"gpt-5.1"});
        let target_model = json!({"instanceId":"codex-a","model":"gpt-5.2"});

        // apply_on_next_turn releases nothing.
        let tx = conn.transaction().unwrap();
        let seq = detach_replaced_sessions(
            &tx,
            &SessionSwitch {
                thread: "t1",
                current_instance: "codex-a",
                target_instance: "codex-a",
                active_provider_thread_id: None,
                current_model_selection: &current_model,
                target_model_selection: &target_model,
                current_runtime_mode: "full-access",
                target_runtime_mode: "full-access",
                current_workspace: "/repo",
                target_workspace: "/repo",
                current_driver: None,
                target_driver: None,
                current_continuation_key: None,
                target_continuation_key: None,
                selection_transition: Some(SelectionTransition::ApplyOnNextTurn),
                reason: "Model selection changed.",
                command: "model-apply",
                time: t_new,
            },
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(seq.is_none());
        assert_eq!(session_status(&conn, "s-current"), "running");
        assert_eq!(session_status(&conn, "s-peer"), "running");

        // restart_session releases only the newest live session.
        let tx = conn.transaction().unwrap();
        let seq = detach_replaced_sessions(
            &tx,
            &SessionSwitch {
                thread: "t1",
                current_instance: "codex-a",
                target_instance: "codex-a",
                active_provider_thread_id: None,
                current_model_selection: &current_model,
                target_model_selection: &target_model,
                current_runtime_mode: "full-access",
                target_runtime_mode: "full-access",
                current_workspace: "/repo",
                target_workspace: "/repo",
                current_driver: None,
                target_driver: None,
                current_continuation_key: None,
                target_continuation_key: None,
                selection_transition: Some(SelectionTransition::RestartSession),
                reason: "Model selection changed.",
                command: "model-restart",
                time: t_new,
            },
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(seq.is_some());
        assert_eq!(session_status(&conn, "s-current"), "stopped");
        assert_eq!(session_status(&conn, "s-peer"), "running");
    }

    #[test]
    fn plan_selection_transition_matches_ts_acp_and_non_acp_rules() {
        let m1 = json!({"instanceId":"antigravity","model":"model-a"});
        let m2 = json!({"instanceId":"antigravity","model":"model-b"});
        let no_switch = json!({"sessions":{"supportsModelSwitchInSession":false}});
        let can_switch = json!({"sessions":{"supportsModelSwitchInSession":true}});

        let err =
            plan_selection_transition(Some("antigravity"), &m1, &m2, Some(&no_switch)).unwrap_err();
        assert_eq!(
            err,
            "The active ACP session does not expose a model-switch capability."
        );
        assert_eq!(
            plan_selection_transition(Some("antigravity"), &m1, &m1, Some(&no_switch)).unwrap(),
            SelectionTransition::ApplyOnNextTurn
        );
        assert_eq!(
            plan_selection_transition(Some("antigravity"), &m1, &m2, Some(&can_switch)).unwrap(),
            SelectionTransition::ApplyOnNextTurn
        );
        assert_eq!(
            plan_selection_transition(Some("antigravity"), &m1, &m2, None).unwrap(),
            SelectionTransition::ApplyOnNextTurn
        );
        assert_eq!(
            plan_selection_transition(Some("codex"), &m1, &m2, Some(&no_switch)).unwrap(),
            SelectionTransition::ApplyOnNextTurn
        );
    }

    #[test]
    fn steer_fallback_policy_chooses_restart_or_queue() {
        assert_eq!(plan_steer_fallback(true, true), "steered");
        assert_eq!(plan_steer_fallback(false, true), "restart_active");
        assert_eq!(plan_steer_fallback(false, false), "queue_after_active");
    }

    #[test]
    fn idle_release_retires_unreferenced_stale_sessions_only() {
        let db = Database::open_in_memory();
        let t_old = "2026-01-01T00:00:00.000Z";
        let t_recent = "2026-01-01T00:59:30.000Z";
        let t_now = "2026-01-01T01:00:00.000Z";
        seed_thread(&db, "t1", "codex", t_old);
        let conn = db.conn.lock().unwrap();
        seed_session(&conn, "s-stale", "t1", "codex", false, t_old);
        seed_session(&conn, "s-bound", "t1", "codex", false, t_old);
        seed_session(&conn, "s-fresh", "t1", "codex", false, t_recent);
        bind(&conn, "s-bound", "t1");

        let retired = release_idle_sessions(&conn, 5 * 60_000, t_now).unwrap();
        assert_eq!(retired, 1);

        let status = |id: &str| -> String {
            conn.query_row(
                "SELECT status FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(status("s-stale"), "stopped");
        assert_eq!(status("s-bound"), "running");
        assert_eq!(status("s-fresh"), "running");
    }
}

/// Decides what to do when a provider refuses or loses control during live steering.
pub(crate) fn plan_steer_fallback(provider_accepted: bool, session_live: bool) -> &'static str {
    if provider_accepted {
        "steered"
    } else if session_live {
        "restart_active"
    } else {
        "queue_after_active"
    }
}

/// Marks unreferenced provider sessions as `stopped` once idle past `max_idle_ms`.
pub(crate) fn release_idle_sessions(
    conn: &Connection,
    max_idle_ms: i64,
    now_iso: &str,
) -> Result<usize, String> {
    let now_ms = chrono::DateTime::parse_from_rfc3339(now_iso)
        .map(|dt| dt.timestamp_millis())
        .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT s.provider_session_id, s.updated_at
               FROM orchestration_v2_projection_provider_sessions s
              WHERE s.status NOT IN ('stopped', 'error')
                AND NOT EXISTS (
                    SELECT 1 FROM orchestration_v2_projection_provider_session_bindings b
                     WHERE b.provider_session_id = s.provider_session_id
                )",
        )
        .map_err(|e| e.to_string())?;
    let candidates: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();
    let mut retired = 0usize;
    for (session_id, updated_at) in candidates {
        let Ok(updated_ms) =
            chrono::DateTime::parse_from_rfc3339(&updated_at).map(|dt| dt.timestamp_millis())
        else {
            continue;
        };
        if now_ms.saturating_sub(updated_ms) >= max_idle_ms {
            let changed = conn
                .execute(
                    "UPDATE orchestration_v2_projection_provider_sessions
                        SET status = 'stopped', updated_at = ?2
                      WHERE provider_session_id = ?1",
                    params![session_id, now_iso],
                )
                .map_err(|e| e.to_string())?;
            retired += changed;
        }
    }
    Ok(retired)
}

/// Periodically retires unreferenced provider sessions that have been idle for 30 minutes.
pub(crate) fn start_idle_release(state: &std::sync::Arc<AppState>) {
    let weak = std::sync::Arc::downgrade(state);
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(std::time::Duration::from_secs(60));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            let now = crate::threads::now();
            if let Ok(conn) = state.db.conn.lock() {
                let _ = release_idle_sessions(&conn, 30 * 60_000, &now);
            };
        }
    });
}
