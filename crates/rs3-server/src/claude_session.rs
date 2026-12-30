use crate::codex_session::Control;
use crate::orchestration::{list, required};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread, ProviderTurn, TurnProcessTree};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

const CLAUDE_CODE_MODEL_ALIASES: &[&str] = &["opus", "sonnet", "haiku", "fable"];
const CLAUDE_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompiledClaudeModelSelection {
    pub(crate) api_model_id: String,
    pub(crate) effort: Option<String>,
    pub(crate) always_thinking_enabled: Option<bool>,
    pub(crate) fast_mode: Option<bool>,
    pub(crate) ultracode: Option<bool>,
    pub(crate) pinned_alias: Option<String>,
    pub(crate) query_identity: String,
}

fn model_option<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"].as_str() == Some(id))
        .and_then(|option| option.get("value"))
}

fn string_option(selection: &Value, id: &str) -> Option<String> {
    model_option(selection, id)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn bool_option(selection: &Value, id: &str) -> Option<bool> {
    model_option(selection, id).and_then(Value::as_bool)
}

struct ClaudeCatalogEntry<'a> {
    slug: &'a str,
    profile: Option<&'a Value>,
}

fn resolve_claude_catalog_entry<'a>(
    manifest: &'a Value,
    slug_or_alias: &str,
) -> Option<ClaudeCatalogEntry<'a>> {
    let trimmed = slug_or_alias.trim();
    if trimmed.is_empty() {
        return None;
    }
    let catalog = &manifest["providers"]["claudeAgent"];
    let models = catalog["models"].as_array()?;
    let model = models
        .iter()
        .find(|entry| entry["slug"].as_str() == Some(trimmed))
        .or_else(|| {
            models.iter().find(|entry| {
                entry["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|alias| alias.eq_ignore_ascii_case(trimmed))
            })
        })?;
    let slug = model["slug"].as_str()?;
    let profile = model["profile"]
        .as_str()
        .and_then(|name| catalog["profiles"].get(name));
    Some(ClaudeCatalogEntry { slug, profile })
}

fn with_ultracode_toggle(descriptors: &[Value]) -> Vec<Value> {
    let Some(effort_index) = descriptors.iter().position(|descriptor| {
        descriptor["id"].as_str() == Some("effort")
            && descriptor["type"].as_str() == Some("select")
            && descriptor["options"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|option| option["id"].as_str() == Some("ultracode"))
    }) else {
        return descriptors.to_vec();
    };
    let mut effort = descriptors[effort_index].clone();
    let options = effort["options"].as_array().cloned().unwrap_or_default();
    let default_id = effort["currentValue"].as_str().or_else(|| {
        options
            .iter()
            .find(|option| option["isDefault"] == true)
            .and_then(|option| option["id"].as_str())
    });
    let ultracode_by_default = default_id == Some("ultracode");
    let has_xhigh = options
        .iter()
        .any(|option| option["id"].as_str() == Some("xhigh"));
    let mut next_options = Vec::with_capacity(options.len());
    for option in &options {
        let mut copy = option.clone();
        let is_default = copy
            .as_object_mut()
            .and_then(|map| map.remove("isDefault"))
            .and_then(|value| value.as_bool())
            == Some(true);
        match copy["id"].as_str() {
            Some("ultracode") if !has_xhigh => {
                let mut xhigh = json!({"id": "xhigh", "label": "Extra High"});
                if is_default {
                    xhigh["isDefault"] = json!(true);
                }
                next_options.push(xhigh);
            }
            Some("ultracode") => {}
            Some("xhigh") if ultracode_by_default => {
                copy["isDefault"] = json!(true);
                next_options.push(copy);
            }
            _ => {
                if is_default && !ultracode_by_default {
                    copy["isDefault"] = json!(true);
                }
                next_options.push(copy);
            }
        }
    }
    if effort["currentValue"].as_str() == Some("ultracode") {
        effort["currentValue"] = json!("xhigh");
    }
    effort["options"] = Value::Array(next_options);
    let mut ultracode_descriptor = json!({
        "id": "ultracode",
        "label": "Ultracode",
        "type": "boolean",
    });
    if ultracode_by_default {
        ultracode_descriptor["currentValue"] = json!(true);
    }
    let mut result = descriptors.to_vec();
    result.splice(effort_index..=effort_index, [effort, ultracode_descriptor]);
    result
}

fn descriptor_current_select_value<'a>(
    descriptor: &'a Value,
    selected: Option<&'a str>,
) -> Option<&'a str> {
    let options = descriptor["options"].as_array()?;
    if let Some(value) = selected {
        if options
            .iter()
            .any(|option| option["id"].as_str() == Some(value))
        {
            return Some(value);
        }
    }
    descriptor["currentValue"].as_str().or_else(|| {
        options
            .iter()
            .find(|option| option["isDefault"] == true)
            .and_then(|option| option["id"].as_str())
    })
}

pub(crate) fn compile_claude_model_selection(selection: &Value) -> CompiledClaudeModelSelection {
    let raw_model = selection["model"].as_str().unwrap_or("default");
    let manifest = crate::providers::bundled_manifest();
    let entry = resolve_claude_catalog_entry(&manifest, raw_model);
    let raw_descriptors = entry
        .as_ref()
        .and_then(|entry| entry.profile)
        .and_then(|profile| profile["capabilities"]["optionDescriptors"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let descriptors = with_ultracode_toggle(raw_descriptors);
    let supports_boolean = |id: &str| {
        descriptors
            .iter()
            .any(|descriptor| descriptor["type"] == "boolean" && descriptor["id"] == id)
    };
    let raw_effort = string_option(selection, "effort");
    let resolved_effort = if entry.is_some() {
        descriptors
            .iter()
            .find(|descriptor| descriptor["id"] == "effort" && descriptor["type"] == "select")
            .and_then(|descriptor| {
                descriptor_current_select_value(descriptor, raw_effort.as_deref())
            })
            .map(str::to_owned)
    } else {
        raw_effort.filter(|value| CLAUDE_EFFORT_LEVELS.contains(&value.as_str()))
    };
    let effort = resolved_effort.and_then(|effort_value| {
        let effort_map = entry
            .as_ref()
            .and_then(|entry| entry.profile)
            .and_then(|profile| profile["adapter"]["claudeCode"]["effortMap"].as_object());
        if let Some(mapped) = effort_map.and_then(|map| map.get(&effort_value)) {
            mapped.as_str().map(str::to_owned)
        } else {
            Some(effort_value)
        }
    });
    let fast_mode =
        supports_boolean("fastMode").then(|| bool_option(selection, "fastMode").unwrap_or(false));
    let always_thinking_enabled = if entry.is_none() || supports_boolean("thinking") {
        bool_option(selection, "thinking")
    } else {
        None
    };
    let ultracode = descriptors
        .iter()
        .find(|descriptor| descriptor["id"] == "ultracode" && descriptor["type"] == "boolean")
        .and_then(|descriptor| {
            bool_option(selection, "ultracode").or_else(|| descriptor["currentValue"].as_bool())
        });
    let base_slug = entry.as_ref().map_or(raw_model, |entry| entry.slug);
    let mut api_model_id = base_slug.to_owned();
    if let Some(model_suffixes) = entry
        .as_ref()
        .and_then(|entry| entry.profile)
        .and_then(|profile| profile["adapter"]["claudeCode"]["modelSuffixes"].as_object())
    {
        for (option_id, suffixes) in model_suffixes {
            let selected = string_option(selection, option_id);
            let value = descriptors
                .iter()
                .find(|descriptor| descriptor["id"] == option_id.as_str())
                .and_then(|descriptor| {
                    descriptor_current_select_value(descriptor, selected.as_deref())
                });
            if let Some(suffix) = value
                .and_then(|value| suffixes.get(value))
                .and_then(Value::as_str)
                .filter(|suffix| !suffix.is_empty())
            {
                api_model_id = format!("{base_slug}{suffix}");
                break;
            }
        }
    }
    let resolved_slug = entry.as_ref().map_or(raw_model, |entry| entry.slug);
    let pinned_alias = (CLAUDE_CODE_MODEL_ALIASES.contains(&api_model_id.as_str())
        && resolved_slug == api_model_id)
        .then(|| api_model_id.clone());
    let mut settings = serde_json::Map::new();
    if let Some(value) = always_thinking_enabled {
        settings.insert("alwaysThinkingEnabled".to_owned(), json!(value));
    }
    if let Some(value) = fast_mode {
        settings.insert("fastMode".to_owned(), json!(value));
    }
    if let Some(value) = ultracode {
        settings.insert("ultracode".to_owned(), json!(value));
    }
    let query_identity = json!({
        "apiModelId": api_model_id,
        "effort": effort,
        "settings": Value::Object(settings),
        "pinnedAlias": pinned_alias,
    })
    .to_string();
    CompiledClaudeModelSelection {
        api_model_id,
        effort,
        always_thinking_enabled,
        fast_mode,
        ultracode,
        pinned_alias,
        query_identity,
    }
}

/// Thinking requires a new process. Clearing effort also requires one to reload user settings
/// instead of model defaults. Matches TS `canApplyClaudeSelectionLive`.
pub(crate) fn can_apply_claude_selection_live(
    live: &CompiledClaudeModelSelection,
    next: &CompiledClaudeModelSelection,
) -> bool {
    live.always_thinking_enabled == next.always_thinking_enabled
        && (next.effort.is_some() || live.effort.is_none())
        && live.pinned_alias == next.pinned_alias
}

pub(crate) fn claude_live_selection_flag_settings(
    selection: &CompiledClaudeModelSelection,
) -> Value {
    let mut settings = serde_json::Map::new();
    if let Some(effort) = &selection.effort {
        settings.insert("effortLevel".to_owned(), json!(effort));
    }
    settings.insert(
        "fastMode".to_owned(),
        selection.fast_mode.map_or(Value::Null, Value::Bool),
    );
    settings.insert(
        "ultracode".to_owned(),
        selection.ultracode.map_or(Value::Null, Value::Bool),
    );
    Value::Object(settings)
}

#[derive(Clone, Debug)]
pub(crate) struct LiveSelectionState {
    pub(crate) selection: CompiledClaudeModelSelection,
    pub(crate) pending_selection: Option<CompiledClaudeModelSelection>,
    pub(crate) opened_permission_mode: String,
    pub(crate) query_policy_permission_mode: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LiveSelectionAction {
    NoOp,
    PendingUpdated,
    ApplyLive {
        send_set_model: bool,
        selection: CompiledClaudeModelSelection,
    },
}

impl LiveSelectionState {
    pub(crate) fn new(
        selection: CompiledClaudeModelSelection,
        permission_mode: impl Into<String>,
    ) -> Self {
        let mode = permission_mode.into();
        Self {
            selection,
            pending_selection: None,
            opened_permission_mode: mode.clone(),
            query_policy_permission_mode: mode,
        }
    }

    pub(crate) fn plan_apply(&mut self, next: CompiledClaudeModelSelection) -> LiveSelectionAction {
        if self.selection.query_identity == next.query_identity
            || !can_apply_claude_selection_live(&self.selection, &next)
        {
            self.pending_selection = None;
            return LiveSelectionAction::NoOp;
        }
        // A model change waits for the running turn to settle, so its run keeps one model.
        if self.selection.api_model_id != next.api_model_id {
            self.pending_selection =
                (self.opened_permission_mode == self.query_policy_permission_mode).then_some(next);
            return LiveSelectionAction::PendingUpdated;
        }
        self.pending_selection = None;
        let send_set_model = self.selection.query_identity.is_empty()
            || self.selection.api_model_id != next.api_model_id;
        LiveSelectionAction::ApplyLive {
            send_set_model,
            selection: next,
        }
    }

    pub(crate) fn mark_failed(&mut self) {
        self.selection.query_identity.clear();
    }

    pub(crate) fn mark_succeeded(&mut self, selection: CompiledClaudeModelSelection) {
        self.selection = selection;
    }
}

pub(crate) struct LiveSelectionUpdate {
    pub(crate) send_set_model: bool,
    pub(crate) selection: CompiledClaudeModelSelection,
}

#[derive(Clone)]
pub(crate) struct LiveQueryHandle {
    state: Arc<Mutex<LiveSelectionState>>,
    tx: mpsc::UnboundedSender<LiveSelectionUpdate>,
}

struct LiveQueryGuard<'a> {
    state: &'a AppState,
    thread_id: String,
}

impl Drop for LiveQueryGuard<'_> {
    fn drop(&mut self) {
        self.state
            .claude
            .live_queries
            .lock()
            .unwrap()
            .remove(&self.thread_id);
    }
}

/// Applies a Claude model selection change to an active live query if one exists.
/// Mirrors TypeScript `ClaudeAdapterV2.applyModelSelection`. Never returns a command error.
pub(crate) fn apply_model_selection(state: &AppState, thread_id: &str, model_selection: &Value) {
    let handle = state
        .claude
        .live_queries
        .lock()
        .unwrap()
        .get(thread_id)
        .cloned();
    let Some(handle) = handle else {
        return;
    };
    let next = compile_claude_model_selection(model_selection);
    let action = {
        let mut live = handle.state.lock().unwrap();
        live.plan_apply(next)
    };
    if let LiveSelectionAction::ApplyLive {
        send_set_model,
        selection,
    } = action
    {
        if handle
            .tx
            .send(LiveSelectionUpdate {
                send_set_model,
                selection,
            })
            .is_err()
        {
            handle.state.lock().unwrap().mark_failed();
            eprintln!(
                "orchestration-v2.claude-live-selection-failed: live Claude query channel closed"
            );
        }
    }
}

fn binary() -> PathBuf {
    #[cfg(windows)]
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            for candidate in [
                directory.join("claude.exe"),
                directory.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
            ] {
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("claude")
}

async fn send(output: &mut (impl AsyncWrite + Unpin), frame: Value) -> Result<(), String> {
    let mut line = frame.to_string();
    line.push('\n');
    output
        .write_all(line.as_bytes())
        .await
        .map_err(|_| "Claude protocol input closed".to_owned())
}

fn control(request: Value) -> (String, Value) {
    let id = uuid::Uuid::new_v4().to_string();
    let frame = json!({"type":"control_request","request_id":id,"request":request});
    (id, frame)
}

fn user_message(text: &str, native: Option<&str>, message: &Value) -> Value {
    let text = format!(
        "{text}{}",
        crate::orchestration_attachments::file_paths(message)
    );
    let mut content = vec![json!({"type":"text","text":text})];
    content.extend(crate::orchestration_attachments::claude_images(message));
    json!({"type":"user","message":{"role":"user","content":content},
        "parent_tool_use_id":null,"session_id":native.unwrap_or_default()})
}

fn approval_response(request_id: &str, original: &Value, response: &Value) -> Value {
    let approved = matches!(
        response["decision"].as_str(),
        Some("accept" | "acceptForSession" | "acceptAlways")
    ) || response["answers"].is_object();
    let mut result = if approved {
        let mut input = original["input"].clone();
        if response["answers"].is_object() {
            input["answers"] = response["answers"].clone();
        }
        json!({"behavior":"allow","updatedInput":input})
    } else {
        json!({"behavior":"deny","message":response["feedback"].as_str().unwrap_or("The user declined this action")})
    };
    if let Some(id) = original.get("tool_use_id") {
        result["toolUseID"] = id.clone();
    }
    json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":result}})
}

fn task_row(
    state: &AppState,
    thread: &str,
    turn: &ProviderTurn,
    frame: &Value,
) -> Result<bool, String> {
    let task = required(frame, "task_id")?;
    let id = format!("node:claude:{}:{task}", turn.run);
    let time = now();
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread is unavailable")?;
    let mut record = if let Some(record) = list(&projection, "subagents")
        .iter()
        .find(|row| row["id"] == id)
    {
        record.clone()
    } else {
        if frame["subtype"] != "task_started" {
            return Ok(false);
        }
        if !matches!(
            frame["task_type"].as_str(),
            Some("local_workflow" | "local_agent")
        ) {
            return Ok(false);
        }
        let node = list(&projection, "runs")
            .iter()
            .find(|row| row["id"] == turn.run)
            .and_then(|row| row["rootNodeId"].as_str())
            .ok_or("The Claude run does not have a root node")?;
        let mut task = json!({
            "id":id,"threadId":thread,"runId":turn.run,"parentNodeId":node,"origin":"provider_native",
            "createdBy":"agent","driver":"claudeAgent","providerInstanceId":turn.instance,"providerThreadId":null,"childThreadId":null,
            "nativeTaskRef":{"driver":"claudeAgent","nativeId":task,"strength":"strong"},
            "prompt":frame["prompt"].as_str().unwrap_or_default(),"title":frame["description"].as_str(),"model":turn.model,
            "status":"running","result":null,"startedAt":time,"completedAt":null,"updatedAt":time,
        });
        if frame["task_type"] == "local_workflow" {
            task["workflow"] = json!({"name":frame["description"].as_str().unwrap_or("Workflow"),"phases":[],"agents":[]});
            if let Some(path) = frame["script_path"].as_str() {
                task["workflow"]["runHandles"] = json!({"scriptPath":path});
            }
        }
        task
    };
    let settled = frame["subtype"] == "task_notification";
    if settled {
        record["status"] = json!(match frame["status"].as_str() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            _ => "interrupted",
        });
        record["completedAt"] = json!(time);
        record["result"] = json!(frame["summary"].as_str());
    } else if let Some(summary) = frame["summary"].as_str() {
        record["progress"] = json!(summary);
    }
    record["updatedAt"] = json!(time);
    let sequence = {
        let conn = state.db.conn.lock().unwrap();
        crate::orchestration_delegation::write_task(&conn, &record, "", &time)?
    };
    publish_shell(state, thread, sequence);
    publish_thread(state, thread);
    Ok(record["status"] == "running")
}

pub(crate) async fn run(
    state: &AppState,
    thread: &str,
    turn: ProviderTurn,
    mut cancelled: oneshot::Receiver<()>,
    mut controls: mpsc::Receiver<Control>,
) -> Option<Result<String, String>> {
    match execute(state, thread, turn, &mut cancelled, &mut controls).await {
        Ok(result) => result.map(Ok),
        Err(error) => Some(Err(error)),
    }
}

async fn execute(
    state: &AppState,
    thread: &str,
    turn: ProviderTurn,
    cancelled: &mut oneshot::Receiver<()>,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<Option<String>, String> {
    if !matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        return Ok(None);
    }
    std::fs::create_dir_all(&turn.cwd).map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(binary());
    command.args([
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
    ]);
    let permission_mode = match (turn.runtime_mode.as_str(), turn.interaction_mode.as_str()) {
        ("read-only", _) | (_, "plan") => "plan",
        ("full-access", _) => "bypassPermissions",
        _ => "default",
    };
    command.arg(permission_mode);
    if let Some(model) = &turn.model {
        command.args(["--model", model]);
    }
    if let Some(native) = &turn.native {
        command.args(["--resume", native]);
    }
    command
        .current_dir(&turn.cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|_| "Cannot start Claude Code")?;
    let tree = TurnProcessTree::attach(&child).map_err(|error| error.to_string())?;
    let mut output = child.stdin.take().ok_or("Claude stdin is unavailable")?;
    let mut frames =
        BufReader::new(child.stdout.take().ok_or("Claude stdout is unavailable")?).lines();
    let (initialize, frame) = control(json!({"subtype":"initialize","hooks":null}));
    send(&mut output, frame).await?;
    let initialized = async {
        while let Some(line) = frames
            .next_line()
            .await
            .map_err(|_| "Could not read the Claude protocol")?
        {
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] == "control_response" && frame["response"]["request_id"] == initialize
            {
                return if frame["response"]["subtype"] == "success" {
                    Ok(())
                } else {
                    Err("Claude rejected initialization")
                };
            }
        }
        Err("Claude closed before initialization")
    };
    tokio::select! {
        biased;
        _ = &mut *cancelled => return Ok(None),
        result = tokio::time::timeout(std::time::Duration::from_secs(30),initialized) => {
            result.map_err(|_| "Claude did not initialize")??;
        }
    }
    crate::orchestration_runtime::session_started(state, thread, &turn)?;
    let initial_model_selection = state
        .db
        .thread_payload(thread)
        .map(|payload| payload["modelSelection"].clone())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| {
            json!({
                "instanceId": turn.instance,
                "model": turn.model.clone().unwrap_or_else(|| "default".to_owned()),
            })
        });
    let live_selection_state = Arc::new(Mutex::new(LiveSelectionState::new(
        compile_claude_model_selection(&initial_model_selection),
        permission_mode,
    )));
    let (live_tx, mut live_rx) = mpsc::unbounded_channel();
    state.claude.live_queries.lock().unwrap().insert(
        thread.to_owned(),
        LiveQueryHandle {
            state: Arc::clone(&live_selection_state),
            tx: live_tx,
        },
    );
    let _live_guard = LiveQueryGuard {
        state,
        thread_id: thread.to_owned(),
    };
    let mut session = turn.native.clone();
    send(
        &mut output,
        user_message(&turn.text, session.as_deref(), &turn.message),
    )
    .await?;
    let result = async {
        let mut pending = HashMap::<String,(String,Value)>::new();
        let mut stops = HashMap::<String,oneshot::Sender<bool>>::new();
        let mut live_selection_requests = HashMap::<String, (bool, CompiledClaudeModelSelection)>::new();
        let mut mcp_requests = HashMap::<String,(&'static str, String, oneshot::Sender<Result<Value, String>>)>::new();
        let mut bridge_keys = vec![thread.to_owned()];
        if let Some(s) = &session { bridge_keys.push(s.clone()); }
        let (_mcp_guard, mut mcp_rx) = crate::mcp_gateway::register_live_mcp_bridge(bridge_keys);
        let mut tasks = HashSet::new();
        let mut commands = HashMap::<String,Value>::new();
        let mut reply = None;
        let mut text = String::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut *cancelled => {
                    let (_,frame) = control(json!({"subtype":"interrupt"}));
                    let _ = send(&mut output,frame).await;
                    return Ok(None);
                }
                Some(update) = live_rx.recv() => {
                    let request = if update.send_set_model {
                        control(json!({"subtype":"set_model","model":update.selection.api_model_id}))
                    } else {
                        control(json!({
                            "subtype":"apply_flag_settings",
                            "settings":claude_live_selection_flag_settings(&update.selection),
                        }))
                    };
                    let (id, frame) = request;
                    if let Err(error) = send(&mut output, frame).await {
                        live_selection_state.lock().unwrap().mark_failed();
                        eprintln!("orchestration-v2.claude-live-selection-failed: {error}");
                    } else {
                        live_selection_requests.insert(id, (update.send_set_model, update.selection));
                    }
                }
                Some(mcp_req) = mcp_rx.recv() => match mcp_req {
                    crate::mcp_gateway::McpBridgeRequest::ListTools { server, reply: reply_tx } => {
                        let (id, frame) = control(json!({"subtype":"mcp_status"}));
                        if let Err(e) = send(&mut output, frame).await {
                            let _ = reply_tx.send(Err(e));
                        } else {
                            let (tx, rx) = oneshot::channel();
                            mcp_requests.insert(id, ("listTools", server, tx));
                            tokio::spawn(async move {
                                let mapped = rx.await.map_err(|_| "Claude session closed".to_owned()).and_then(|r| r).map(|val| {
                                    val.as_array().cloned().unwrap_or_default()
                                });
                                let _ = reply_tx.send(mapped);
                            });
                        }
                    }
                    crate::mcp_gateway::McpBridgeRequest::CallTool { server, tool, arguments, reply: reply_tx } => {
                        let tool_name = crate::mcp_gateway::claude_mcp_tool_name(&server, &tool);
                        let (id, frame) = control(json!({"subtype":"mcp_call","tool":tool_name,"arguments":arguments}));
                        if let Err(e) = send(&mut output, frame).await {
                            let _ = reply_tx.send(Err(e));
                        } else {
                            mcp_requests.insert(id, ("callTool", server, reply_tx));
                        }
                    }
                    crate::mcp_gateway::McpBridgeRequest::ReadResource { server, uri, reply: reply_tx } => {
                        let (id, frame) = control(json!({"subtype":"mcp_read_resource","serverName":server,"uri":uri}));
                        if let Err(e) = send(&mut output, frame).await {
                            let _ = reply_tx.send(Err(e));
                        } else {
                            mcp_requests.insert(id, ("readResource", server, reply_tx));
                        }
                    }
                },
                Some(control_request) = controls.recv() => match control_request {
                    Control::StopTask {task_id,confirmed} => {
                        if !tasks.contains(&task_id) { let _ = confirmed.send(false); continue; }
                        let (id,frame) = control(json!({"subtype":"stop_task","task_id":task_id}));
                        send(&mut output,frame).await?;
                        stops.insert(id,confirmed);
                    }
                    Control::Steer {message,item_id} => {
                        send(&mut output,user_message(message["text"].as_str().unwrap_or_default(),session.as_deref(),&message)).await?;
                        crate::orchestration_runtime::finish_steer(state,thread,&item_id,true);
                    }
                    Control::Reply {request_id,reply} => {
                        if let Some((id,message)) = pending.remove(&request_id) {
                            send(&mut output,approval_response(&id,&message,&reply)).await?;
                        }
                    }
                },
                line = frames.next_line() => {
                    let line = line.map_err(|_| "Could not read the Claude protocol")?.ok_or("Claude session closed")?;
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue; };
                    match frame["type"].as_str() {
                        Some("system") => {
                            match frame["subtype"].as_str() {
                                Some("init") => {
                                    if let Some(native) = frame["session_id"].as_str() {
                                        state.db.set_native_thread_id(thread,&turn.run,native,&turn.cwd);
                                        session = Some(native.to_owned());
                                    }
                                }
                                Some("task_started"|"task_progress"|"task_notification") => {
                                    if let Some(task) = frame["task_id"].as_str() {
                                        if task_row(state,thread,&turn,&frame)? { tasks.insert(task.to_owned()); }
                                        else { tasks.remove(task); }
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some("assistant") => {
                            for block in list(&frame["message"],"content") {
                                if block["type"] == "text" {
                                    if let Some(next) = block["text"].as_str() {
                                        if !text.is_empty() { text.push_str("\n\n"); }
                                        text.push_str(next);
                                    }
                                } else if block["type"] == "tool_use" && block["name"] == "Bash" {
                                    let id = required(block,"id")?;
                                    let item = json!({"id":id,"command":block["input"]["command"]});
                                    crate::orchestration_work::record_command(state,thread,&turn.run,&item,false,None)?;
                                    commands.insert(id.to_owned(),item);
                                }
                            }
                        }
                        Some("user") => {
                            for block in list(&frame["message"],"content").iter().filter(|block|block["type"] == "tool_result") {
                                let Some(mut item) = block["tool_use_id"].as_str().and_then(|id|commands.remove(id)) else { continue; };
                                let content = &block["content"];
                                let output = content.as_str().map(str::to_owned).unwrap_or_else(||
                                    content.as_array().into_iter().flatten().filter_map(|block| block["text"].as_str())
                                        .collect::<Vec<_>>().join("\n"));
                                item["aggregated_output"] = json!(output);
                                if block["is_error"] == true { item["status"] = json!("failed"); }
                                crate::orchestration_work::record_command(state,thread,&turn.run,&item,true,None)?;
                            }
                        }
                        Some("result") => {
                            if frame["is_error"] == true { return Err("Claude reported a turn failure".into()); }
                            reply = Some(frame["result"].as_str().unwrap_or(&text).to_owned());
                        }
                        Some("control_response") => {
                            if let Some(id) = frame["response"]["request_id"].as_str() {
                                if let Some(confirm) = stops.remove(id) {
                                    let _ = confirm.send(frame["response"]["subtype"] == "success");
                                } else if let Some((was_set_model, selection)) = live_selection_requests.remove(id) {
                                    if frame["response"]["subtype"] != "success" {
                                        live_selection_state.lock().unwrap().mark_failed();
                                        let detail = frame["response"]["error"].as_str().unwrap_or("request rejected");
                                        eprintln!("orchestration-v2.claude-live-selection-failed: {detail}");
                                    } else if was_set_model {
                                        let (next_id, next_frame) = control(json!({
                                            "subtype":"apply_flag_settings",
                                            "settings":claude_live_selection_flag_settings(&selection),
                                        }));
                                        if let Err(error) = send(&mut output, next_frame).await {
                                            live_selection_state.lock().unwrap().mark_failed();
                                            eprintln!("orchestration-v2.claude-live-selection-failed: {error}");
                                        } else {
                                            live_selection_requests.insert(next_id, (false, selection));
                                        }
                                    } else {
                                        live_selection_state.lock().unwrap().mark_succeeded(selection);
                                    }
                                } else if let Some((kind, server, reply_tx)) = mcp_requests.remove(id) {
                                    if frame["response"]["subtype"] != "success" {
                                        let msg = frame["response"]["error"].as_str().unwrap_or("Claude MCP request failed");
                                        let _ = reply_tx.send(Err(msg.to_owned()));
                                    } else {
                                        let res = &frame["response"]["response"];
                                        let value = match kind {
                                            "listTools" => {
                                                let servers = res
                                                    .get("mcpServers")
                                                    .or_else(|| res.get("servers"))
                                                    .and_then(Value::as_array);
                                                let tools = servers
                                                    .and_then(|arr| arr.iter().find(|s| s["name"] == server))
                                                    .and_then(|s| s["tools"].as_array())
                                                    .cloned()
                                                    .unwrap_or_default();
                                                json!(tools)
                                            }
                                            "callTool" => {
                                                let mut out = json!({ "content": res["content"].clone() });
                                                if let Some(sc) = res.get("structuredContent").filter(|v| !v.is_null()) {
                                                    out["structuredContent"] = sc.clone();
                                                }
                                                if res["isError"] == true {
                                                    out["isError"] = json!(true);
                                                }
                                                if let Some(meta) = res.get("_meta").filter(|v| !v.is_null()) {
                                                    out["_meta"] = meta.clone();
                                                }
                                                out
                                            }
                                            _ => json!({ "contents": res["contents"].clone() }),
                                        };
                                        let _ = reply_tx.send(Ok(value));
                                    }
                                }
                            }
                        }
                        Some("control_request") => {
                            let request_id = required(&frame,"request_id")?;
                            let request = &frame["request"];
                            if request["subtype"] != "can_use_tool" {
                                send(&mut output,json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,
                                    "error":"Unsupported Claude control request"}})).await?;
                                continue;
                            }
                            let (kind,data) = if request["tool_name"] == "AskUserQuestion" {
                                let questions: Vec<_> = list(&request["input"],"questions").iter().enumerate().map(|(index,question)| {
                                    let mut question = question.clone();
                                    question["id"] = json!(index.to_string());
                                    question
                                }).collect();
                                ("user_input",json!({"questions":questions}))
                            } else if request["tool_name"] == "Bash" {
                                ("command",json!({"command":request["input"]["command"],"reason":request["decision_reason"]}))
                            } else {
                                ("file-change",json!({"reason":request["decision_reason"]}))
                            };
                            match crate::orchestration_runtime::begin(state,thread,&turn.run,kind,&data,&json!(request_id)) {
                                Ok(id) => { pending.insert(id,(request_id.to_owned(),request.clone())); }
                                Err(_) => send(&mut output,approval_response(request_id,request,&json!({"decision":"cancel"}))).await?,
                            }
                        }
                        _ => {}
                    }
                    if reply.is_some() && tasks.is_empty() { return Ok(reply); }
                }
            }
        }
    }.await;
    drop(output);
    drop(tree);
    let _ = child.kill().await;
    crate::orchestration_runtime::session_ended(state, thread, &turn.run);
    result
}

pub(crate) async fn title(cwd: &str, model: &str, prompt: &str) -> Result<String, String> {
    std::fs::create_dir_all(cwd).map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(binary());
    command.args([
        "--print",
        "--permission-mode",
        "plan",
        "--no-session-persistence",
        "--model",
        model,
    ]);
    command
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(45), child.wait_with_output())
        .await
        .map_err(|_| "Title generation timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Title generation failed".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

const INVESTIGATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const CLAUDE_INVESTIGATION_TOOLS: &str = "Read,Grep,Glob,Bash";
const CLAUDE_INVESTIGATION_ALLOWED: &str = "Read,Grep,Glob,Bash(git:*)";
const CLAUDE_INVESTIGATION_DENIED: &str =
    "Edit,Write,NotebookEdit,WebFetch,WebSearch,Task,Agent,Bash(rm:*),Bash(git push:*),Bash(git commit:*),Bash(git checkout:*),Bash(git reset:*)";

/// Runs a read-only investigation prompt in `cwd` using the Claude CLI and returns stdout.
pub(crate) async fn investigate(
    cwd: &str,
    model: &str,
    prompt: &str,
    json_schema: &str,
) -> Result<String, String> {
    std::fs::create_dir_all(cwd).map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(binary());
    command.args([
        "-p",
        "--output-format",
        "json",
        "--json-schema",
        json_schema,
        "--model",
        model,
        "--tools",
        CLAUDE_INVESTIGATION_TOOLS,
        "--allowedTools",
        CLAUDE_INVESTIGATION_ALLOWED,
        "--disallowedTools",
        CLAUDE_INVESTIGATION_DENIED,
        "--setting-sources",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--permission-mode",
        "dontAsk",
    ]);
    command
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(INVESTIGATION_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "Review guide investigation timed out.".to_owned())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            "Claude review guide generation failed.".into()
        } else {
            format!(
                "Claude review guide generation failed: {}",
                detail.chars().take(300).collect::<String>()
            )
        });
    }
    let raw = String::from_utf8_lossy(&output.stdout).into_owned();
    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
        if let Some(structured) = parsed.get("structured_output").filter(|v| !v.is_null()) {
            return Ok(structured.to_string());
        }
        if let Some(result) = parsed.get("result").and_then(Value::as_str) {
            return Ok(result.to_owned());
        }
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_task_uses_the_provider_task_id_and_correlated_response() {
        let (id, frame) = control(json!({"subtype":"stop_task","task_id":"task"}));
        assert_eq!(frame["request"]["task_id"], "task");
        assert_eq!(frame["request_id"], id);
        assert_eq!(frame["type"], "control_request");
    }

    #[test]
    fn compile_and_can_apply_live_match_typescript_rules() {
        let base = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [
                {"id": "effort", "value": "high"},
                {"id": "fastMode", "value": false},
                {"id": "thinking", "value": true}
            ]
        }));
        assert_eq!(base.api_model_id, "claude-sonnet-4-5");
        assert_eq!(base.effort.as_deref(), Some("high"));
        assert_eq!(base.always_thinking_enabled, Some(true));
        assert_eq!(base.fast_mode, None);
        assert_eq!(base.pinned_alias, None);

        let flag_change = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [
                {"id": "effort", "value": "max"},
                {"id": "fastMode", "value": true},
                {"id": "thinking", "value": true}
            ]
        }));
        assert!(can_apply_claude_selection_live(&base, &flag_change));
        assert_eq!(
            claude_live_selection_flag_settings(&flag_change),
            json!({"effortLevel": "max", "fastMode": null, "ultracode": null})
        );

        let opus_base = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-5-5",
            "options": [{"id": "effort", "value": "medium"}, {"id": "fastMode", "value": false}]
        }));
        let opus_fast = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-5-5",
            "options": [{"id": "effort", "value": "max"}, {"id": "fastMode", "value": true}]
        }));
        assert_eq!(opus_base.fast_mode, Some(false));
        assert!(can_apply_claude_selection_live(&opus_base, &opus_fast));
        assert_eq!(
            claude_live_selection_flag_settings(&opus_fast),
            json!({"effortLevel": "max", "fastMode": true, "ultracode": null})
        );

        let thinking_change = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [
                {"id": "effort", "value": "high"},
                {"id": "thinking", "value": false}
            ]
        }));
        assert!(!can_apply_claude_selection_live(&base, &thinking_change));

        let cleared_effort = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [{"id": "thinking", "value": true}]
        }));
        assert!(!can_apply_claude_selection_live(&base, &cleared_effort));

        let aliased = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "opus",
            "options": [{"id": "thinking", "value": true}]
        }));
        // Built-in alias routes through the catalog to claude-opus-5-5 and is not pinned.
        assert_eq!(aliased.api_model_id, "claude-opus-5-5");
        assert_eq!(aliased.pinned_alias, None);
        assert_eq!(aliased.effort.as_deref(), Some("medium"));
        assert_eq!(aliased.fast_mode, Some(false));
        assert_eq!(aliased.always_thinking_enabled, None);
    }

    #[test]
    fn compile_uses_bundled_claude_catalog_rules() {
        // claude-opus-4-6 defaults to 1m context window suffix and supports fastMode, not thinking.
        let opus_46 = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-6",
            "options": [{"id": "thinking", "value": true}]
        }));
        assert_eq!(opus_46.api_model_id, "claude-opus-4-6[1m]");
        assert_eq!(opus_46.effort.as_deref(), Some("high"));
        assert_eq!(opus_46.fast_mode, Some(false));
        assert_eq!(opus_46.always_thinking_enabled, None);
        assert_eq!(opus_46.ultracode, None);

        // Explicit 200k omits the [1m] suffix.
        let opus_46_200k = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-6",
            "options": [{"id": "contextWindow", "value": "200k"}]
        }));
        assert_eq!(opus_46_200k.api_model_id, "claude-opus-4-6");

        // claude-opus-4-7 maps xhigh -> max via effortMap.
        let opus_47 = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-7",
            "options": [{"id": "effort", "value": "xhigh"}]
        }));
        assert_eq!(opus_47.effort.as_deref(), Some("max"));

        // claude-sonnet-4-6 maps max -> high via effortMap.
        let sonnet_46 = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-6",
            "options": [{"id": "effort", "value": "max"}]
        }));
        assert_eq!(sonnet_46.effort.as_deref(), Some("high"));
        assert_eq!(sonnet_46.api_model_id, "claude-sonnet-4-6");

        // claude-haiku-4-5 supports thinking, not effort/fastMode/ultracode.
        let haiku_45 = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-haiku-4-5",
            "options": [
                {"id": "thinking", "value": false},
                {"id": "effort", "value": "high"},
                {"id": "fastMode", "value": true},
                {"id": "ultracode", "value": true}
            ]
        }));
        assert_eq!(haiku_45.always_thinking_enabled, Some(false));
        assert_eq!(haiku_45.effort, None);
        assert_eq!(haiku_45.fast_mode, None);
        assert_eq!(haiku_45.ultracode, None);

        // ultrathink maps to null effort in catalog effortMap.
        let ultrathink = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-5-5",
            "options": [
                {"id": "effort", "value": "ultrathink"},
                {"id": "ultracode", "value": true}
            ]
        }));
        assert_eq!(ultrathink.effort, None);
        assert_eq!(ultrathink.ultracode, Some(true));
        assert_eq!(ultrathink.fast_mode, Some(false));
    }

    #[test]
    fn live_selection_state_handles_pending_and_failure_reset() {
        let base = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [{"id": "effort", "value": "medium"}]
        }));
        let mut state = LiveSelectionState::new(base.clone(), "default");

        // Unchanged identity clears any pending selection.
        let model_change = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-6",
            "options": [{"id": "effort", "value": "medium"}]
        }));
        assert_eq!(
            state.plan_apply(model_change.clone()),
            LiveSelectionAction::PendingUpdated
        );
        assert_eq!(state.pending_selection, Some(model_change.clone()));
        assert_eq!(state.plan_apply(base.clone()), LiveSelectionAction::NoOp);
        assert_eq!(state.pending_selection, None);

        // Mismatched permission modes clear pending selection on model change.
        state.opened_permission_mode = "plan".to_owned();
        assert_eq!(
            state.plan_apply(model_change),
            LiveSelectionAction::PendingUpdated
        );
        assert_eq!(state.pending_selection, None);

        // Flag-only change skips setModel when query identity is non-empty.
        let flag_only = compile_claude_model_selection(&json!({
            "instanceId": "claudeAgent",
            "model": "claude-sonnet-4-5",
            "options": [{"id": "effort", "value": "high"}, {"id": "fastMode", "value": true}]
        }));
        assert_eq!(
            state.plan_apply(flag_only.clone()),
            LiveSelectionAction::ApplyLive {
                send_set_model: false,
                selection: flag_only.clone(),
            }
        );

        // Failed update clears query identity so next apply sends setModel.
        state.mark_failed();
        assert!(state.selection.query_identity.is_empty());
        assert_eq!(
            state.plan_apply(flag_only.clone()),
            LiveSelectionAction::ApplyLive {
                send_set_model: true,
                selection: flag_only,
            }
        );
    }
}
