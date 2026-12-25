use super::process::{string, Instance, Wire, DRIVER};
use super::status;
use crate::db::ClaudeRun;
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{timeout, Instant};

pub(super) struct ActiveTurn {
    group: String,
    run: String,
    session: String,
    stop: watch::Sender<bool>,
    responses: mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<HashMap<String, RequestKind>>>,
}

#[derive(Clone)]
enum RequestKind {
    Approval { remember: bool },
    Question,
    Elicitation { content: Value },
}

pub(crate) async fn stop_group(state: &AppState, group: &str) {
    let stopping: Vec<_> = state
        .claude
        .turns
        .lock()
        .unwrap()
        .values()
        .filter(|turn| turn.group == group)
        .map(|turn| {
            turn.stop.send_replace(true);
            turn.stop.clone()
        })
        .collect();
    for stop in stopping {
        stop.closed().await;
    }
}

pub(crate) fn command(state: &Arc<AppState>, command: &Value) -> Option<Result<Value, String>> {
    let kind = string(command, "type")?;
    if !matches!(
        kind,
        "thread.stop"
            | "runtime-request.respond"
            | "thread.user-input.dismiss"
            | "provider-session.detach"
            | "run.interrupt"
            | "queue.resume"
            | "queued-run.start"
            | "queued-run.cancel"
            | "queued-run.reorder"
            | "queued-run.edit"
            | "queued-message.promote-to-steer"
            | "subagent.stop"
            | "prepared-run.release"
    ) {
        return None;
    }
    let thread_id = string(command, "threadId")?;
    let mut turns = state.claude.turns.lock().unwrap();
    let mut queues = state.claude.queues.lock().unwrap();
    let queued = queues
        .entry(thread_id.to_owned())
        .or_insert_with(|| load_queue(state, thread_id));
    let active = turns.get(thread_id);
    if active.is_none() && queued.work.is_empty() {
        let thread = state.db.thread_payload(thread_id)?;
        Instance::from_settings(
            &state.settings.current(),
            string(&thread["modelSelection"], "instanceId")
                .or_else(|| string(&thread, "providerInstanceId"))?,
        )?;
    }
    if kind.starts_with("queued-") || matches!(kind, "queue.resume" | "prepared-run.release") {
        return Some(queue_command(state, command, thread_id, &mut turns, queued));
    }
    let reply = || json!({"sequence":state.db.max_sequence()});
    if matches!(
        kind,
        "thread.stop" | "run.interrupt" | "provider-session.detach"
    ) {
        let targeted = match (kind, active) {
            ("provider-session.detach", Some(active)) => {
                command["providerSessionId"] == active.session
            }
            ("run.interrupt", Some(active)) => command["runId"] == active.run,
            (_, Some(_)) => true,
            _ => active.is_none(),
        };
        if targeted
            && kind != "provider-session.detach"
            && command["holdQueue"] != false
            && !queued.work.is_empty()
        {
            queued.held = true;
            let _ = state
                .db
                .claude_queue_positions(thread_id, &queued.ids(), true);
        }
        if targeted {
            if let Some(active) = active {
                active.stop.send_replace(true);
            }
        }
        return Some(Ok(reply()));
    }
    if kind == "subagent.stop" {
        return Some(
            active
                .ok_or_else(|| "This Claude session has stopped.".to_owned())
                .and_then(|a| {
                    a.responses
                        .send(command.clone())
                        .map_err(|_| "This Claude session has stopped.".to_owned())
                })
                .map(|_| reply()),
        );
    }
    let Some(active) = active else {
        return Some(Err("This Claude request has expired.".into()));
    };
    let Some(id) = string(command, "requestId") else {
        return Some(Err("requestId is required".into()));
    };
    let mut pending = active.pending.lock().unwrap();
    let Some(request) = pending.get(id) else {
        return Some(Err("This Claude request has expired.".into()));
    };
    let decision = string(command, "decision");
    let valid = match request {
        RequestKind::Approval { remember } => match decision {
            Some("acceptForSession") => *remember,
            Some("accept" | "decline" | "cancel") => true,
            _ => false,
        },
        RequestKind::Question => {
            kind == "thread.user-input.dismiss" || command["answers"].is_object()
        }
        RequestKind::Elicitation { .. } => {
            matches!(
                decision,
                Some("accept" | "acceptForSession" | "decline" | "cancel")
            )
        }
    };
    if !valid {
        return Some(Err(
            "Claude does not accept that response to this request.".into()
        ));
    }
    if active.responses.send(command.clone()).is_err() {
        return Some(Err("This Claude request has expired.".into()));
    }
    pending.remove(id);
    Some(Ok(reply()))
}

pub(crate) fn start_turn(
    state: &Arc<AppState>,
    thread: &Value,
    cwd: String,
    message: &Value,
    message_id: &str,
    text: &str,
    command_id: &str,
) -> Option<Result<(i64, i64, String), String>> {
    let mut thread = thread.clone();
    if let Some(selection) = message
        .get("modelSelection")
        .filter(|selection| selection.is_object())
    {
        thread["modelSelection"] = selection.clone();
    }
    let provider = string(&thread["modelSelection"], "instanceId")
        .or_else(|| string(&thread, "providerInstanceId"))?;
    let settings = state.settings.current();
    let mut instance = Instance::from_settings(&settings, provider)?;
    if let Some(project) = string(&thread, "projectId") {
        if let Some(enabled) = settings["projectSettingsOverrides"][project]["providerInstances"]
            [provider]["enabled"]
            .as_bool()
        {
            instance.enabled &= enabled;
        }
    }
    Some(start(
        state, instance, &thread, cwd, message, message_id, text, command_id,
    ))
}

#[derive(Default)]
pub(super) struct Queue {
    held: bool,
    work: std::collections::VecDeque<Work>,
}

impl Queue {
    fn ids(&self) -> Vec<&str> {
        self.work
            .iter()
            .map(|work| work.result.2.as_str())
            .collect()
    }
}

pub(super) fn restore_queues(state: &Arc<AppState>) {
    let mut turns = state.claude.turns.lock().unwrap();
    let mut queues = state.claude.queues.lock().unwrap();
    for thread in state.db.claude_queued_threads() {
        let queue = queues
            .entry(thread.clone())
            .or_insert_with(|| load_queue(state, &thread));
        advance(state, &thread, &mut turns, queue);
    }
}

fn load_queue(state: &AppState, id: &str) -> Queue {
    let Some(thread) = state.db.thread_payload(id) else {
        return Queue::default();
    };
    let cwd = crate::threads::thread_cwd(state, &thread);
    let held = thread["queueHeld"] == true;
    let settings = state.settings.current();
    let work = state
        .db
        .claude_queued(id)
        .into_iter()
        .filter_map(|(run, message)| {
            let mut thread = thread.clone();
            let instance = Instance::from_settings(&settings, string(&run, "providerInstanceId")?)?;
            thread["modelSelection"] = run["modelSelection"].clone();
            Some(Work {
                thread,
                instance,
                cwd: cwd.clone(),
                text: message["text"].as_str()?.into(),
                attachments: message["attachments"].clone(),
                fresh: run["freshContext"] == true,
                result: (
                    state.db.max_sequence(),
                    run["ordinal"].as_i64()?,
                    string(&run, "id")?.into(),
                ),
            })
        })
        .collect();
    Queue { held, work }
}

struct Work {
    thread: Value,
    instance: Instance,
    cwd: String,
    text: String,
    attachments: Value,
    fresh: bool,
    result: (i64, i64, String),
}

fn start(
    state: &Arc<AppState>,
    instance: Instance,
    thread: &Value,
    cwd: String,
    message: &Value,
    message_id: &str,
    text: &str,
    command_id: &str,
) -> Result<(i64, i64, String), String> {
    if !instance.enabled {
        return Err("Claude is disabled in T3 Code settings.".into());
    }
    let thread_id = string(thread, "id").ok_or("thread id is required")?;
    let signing_out = state.claude.auth.logging_out.lock().unwrap();
    if signing_out.contains(&instance.group()) {
        return Err("Claude Code sign-out is in progress.".into());
    }
    let mut turns = state.claude.turns.lock().unwrap();
    if let Some(previous) = state.db.claude_message_run(thread_id, message_id) {
        return Ok(previous);
    }
    let attachments = super::attachments::claim(state, thread_id, &message["attachments"])?;
    let mut queues = state.claude.queues.lock().unwrap();
    let queue = queues
        .entry(thread_id.into())
        .or_insert_with(|| load_queue(state, thread_id));
    let mode = string(&message["dispatchMode"], "type").unwrap_or("start_immediately");
    let active = turns.get(thread_id);
    if mode == "steer_active" {
        let active = active
            .filter(|a| message["dispatchMode"]["targetRunId"] == a.run)
            .ok_or("The Claude turn is no longer active.")?;
        return steer(
            state,
            active,
            thread_id,
            message_id,
            text,
            &attachments,
            command_id,
        );
    }
    let restart = mode == "restart_active"
        && active.is_some_and(|a| message["dispatchMode"]["targetRunId"] == a.run);
    let queued = active.is_some() || queue.held || !queue.work.is_empty() || mode == "defer_start";
    if mode == "defer_start" {
        queue.held = true;
    }
    let position = queued.then_some(queue.work.len() + 1);
    let result = state.db.add_claude_user_message(
        thread_id,
        message_id,
        text,
        command_id,
        &now(),
        DRIVER,
        Some(&thread["modelSelection"]),
        Some(&attachments),
        position,
    )?;
    let work = Work {
        thread: thread.clone(),
        instance,
        cwd,
        text: text.into(),
        attachments,
        fresh: message["freshContext"] == true,
        result: result.clone(),
    };
    if queued {
        if restart {
            queue.work.push_front(work);
            queue.held = false;
            active.unwrap().stop.send_replace(true);
        } else {
            queue.work.push_back(work);
        }
        state
            .db
            .claude_queue_positions(thread_id, &queue.ids(), queue.held)
            .map_err(|e| e.to_string())?;
        advance(state, thread_id, &mut turns, queue);
    } else {
        spawn(state, thread_id, &mut turns, work);
    }
    publish_shell(state, thread_id, state.db.max_sequence());
    publish_thread(state, thread_id);
    Ok(result)
}

fn steer(
    state: &AppState,
    active: &ActiveTurn,
    thread: &str,
    id: &str,
    text: &str,
    attachments: &Value,
    command: &str,
) -> Result<(i64, i64, String), String> {
    let content = super::attachments::prompt(state, text, attachments)?;
    let result = state
        .db
        .claude_steer(thread, &active.run, id, text, attachments, command)
        .map_err(|e| e.to_string())?;
    active.responses.send(json!({"type":"claude-steer","uuid":uuid::Uuid::new_v4().to_string(),"content":content}))
        .map_err(|_|"The Claude turn is no longer active.".to_owned())?;
    publish_thread(state, thread);
    Ok(result)
}

fn queue_command(
    state: &Arc<AppState>,
    command: &Value,
    thread: &str,
    turns: &mut HashMap<String, ActiveTurn>,
    queue: &mut Queue,
) -> Result<Value, String> {
    let kind = command["type"].as_str().unwrap_or_default();
    let id = string(command, "runId").or_else(|| string(command, "queuedRunId"));
    if kind == "queue.resume" {
        queue.held = false;
    } else {
        let index = queue
            .work
            .iter()
            .position(|w| Some(w.result.2.as_str()) == id)
            .ok_or("The queued Claude turn is no longer available.")?;
        let work = &mut queue.work[index];
        match kind {
            "queued-run.start" | "prepared-run.release" => {
                let work = queue.work.remove(index).unwrap();
                queue.work.push_front(work);
                queue.held = false;
            }
            "queued-run.cancel" => {
                state
                    .db
                    .claude_queue_status(thread, &work.result.2, "cancelled")
                    .map_err(|e| e.to_string())?;
                queue.work.remove(index);
            }
            "queued-run.reorder" => {
                let work = queue.work.remove(index).unwrap();
                let before = string(command, "beforeRunId");
                let target = queue
                    .work
                    .iter()
                    .position(|w| Some(w.result.2.as_str()) == before)
                    .unwrap_or(queue.work.len());
                queue.work.insert(target, work);
            }
            "queued-run.edit" => {
                let text = command["text"]
                    .as_str()
                    .ok_or("Message text is required.")?;
                let attachments = match command.get("attachments") {
                    Some(value) => super::attachments::claim(state, thread, value)?,
                    None => work.attachments.clone(),
                };
                if let Some(model) = command.get("modelSelection") {
                    let id = string(model, "instanceId").ok_or("Model provider is required.")?;
                    let instance = Instance::from_settings(&state.settings.current(), id)
                        .filter(|i| i.enabled)
                        .ok_or("Choose an enabled Claude provider for this turn.")?;
                    work.thread["modelSelection"] = model.clone();
                    work.instance = instance;
                }
                state
                    .db
                    .claude_queue_edit(
                        thread,
                        &work.result.2,
                        text,
                        &attachments,
                        &work.thread["modelSelection"],
                    )
                    .map_err(|e| e.to_string())?;
                work.text = text.into();
                work.attachments = attachments;
            }
            "queued-message.promote-to-steer" => {
                let active = turns
                    .get(thread)
                    .filter(|a| command["targetRunId"] == a.run)
                    .ok_or("The Claude turn is no longer active.")?;
                let work = queue.work.remove(index).unwrap();
                let (message, text, attachments) = state
                    .db
                    .claude_promote(thread, &work.result.2, &active.run)
                    .map_err(|e| e.to_string())?;
                let content = super::attachments::prompt(state, &text, &attachments)?;
                active
                    .responses
                    .send(json!({"type":"claude-steer","uuid":message,"content":content}))
                    .map_err(|_| "The Claude turn is no longer active.")?;
            }
            _ => return Err("Unknown queue command.".into()),
        }
    }
    state
        .db
        .claude_queue_positions(thread, &queue.ids(), queue.held)
        .map_err(|e| e.to_string())?;
    advance(state, thread, turns, queue);
    publish_shell(state, thread, state.db.max_sequence());
    publish_thread(state, thread);
    Ok(json!({"sequence":state.db.max_sequence()}))
}

fn advance(
    state: &Arc<AppState>,
    thread: &str,
    turns: &mut HashMap<String, ActiveTurn>,
    queue: &mut Queue,
) {
    if queue.held
        || turns.contains_key(thread)
        || queue.work.front().is_some_and(|job| !job.instance.enabled)
    {
        return;
    }
    if let Some(work) = queue.work.pop_front() {
        if state
            .db
            .claude_queue_status(thread, &work.result.2, "running")
            .is_ok()
        {
            let _ = state
                .db
                .claude_queue_positions(thread, &queue.ids(), queue.held);
            spawn(state, thread, turns, work);
        }
    }
}

fn spawn(
    state: &Arc<AppState>,
    thread_id: &str,
    turns: &mut HashMap<String, ActiveTurn>,
    work: Work,
) {
    let run = ClaudeRun {
        thread: thread_id.into(),
        run: work.result.2.clone(),
        ordinal: work.result.1,
        node: format!(
            "node:run:run%3Athread%3A{thread_id}%3Aordinal%3A{}:root",
            work.result.1
        ),
        provider: work.instance.id.clone(),
        session: format!("claude-session:{}", uuid::Uuid::new_v4()),
        turn: format!("claude-turn:{}", work.result.2),
        opened_at: now(),
    };
    let group = work.instance.group();
    let fingerprint = format!("rs3:{:x}", Sha256::digest(group.as_bytes()));
    let resume = (!work.fresh)
        .then(|| {
            state
                .db
                .claude_resume(thread_id, &work.instance.id, &fingerprint)
        })
        .flatten();
    let (stop, mut stopping) = watch::channel(false);
    let (responses, mut commands) = mpsc::unbounded_channel();
    let pending = Arc::new(Mutex::new(HashMap::new()));
    turns.insert(
        thread_id.into(),
        ActiveTurn {
            group,
            run: run.run.clone(),
            session: run.session.clone(),
            stop,
            responses,
            pending: pending.clone(),
        },
    );
    let state = state.clone();
    tokio::spawn(async move {
        let installation_gate = state.providers.updates.gate("claudeAgent");
        let _turn = installation_gate.read().await;
        let mut output = Output::default();
        let outcome = run_turn(
            &state,
            &work.instance,
            &run,
            &work.thread,
            &work.cwd,
            &work.text,
            &work.attachments,
            resume.as_deref(),
            &fingerprint,
            &mut output,
            &mut stopping,
            &mut commands,
            &pending,
        )
        .await;
        output.settle(&state, &run, outcome.status);
        pending.lock().unwrap().clear();
        let forget = if outcome.resume_missing {
            resume.as_deref()
        } else {
            None
        };
        let _ = state
            .db
            .claude_finish(&run, outcome.status, outcome.detail, outcome.class, forget);
        let mut turns = state.claude.turns.lock().unwrap();
        turns.remove(&run.thread);
        if let Some(queue) = state.claude.queues.lock().unwrap().get_mut(&run.thread) {
            advance(&state, &run.thread, &mut turns, queue);
        }
        drop(turns);
        publish_shell(&state, &run.thread, state.db.max_sequence());
        publish_thread(&state, &run.thread);
    });
}

fn is_t3_mcp_server(settings: &Value, name: &str) -> bool {
    if settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.contains_key(name))
    {
        return true;
    }
    settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .is_some_and(|projects| {
            projects.values().any(|project| {
                project
                    .get("mcpServers")
                    .and_then(Value::as_object)
                    .and_then(|servers| servers.get(name))
                    .and_then(|entry| entry.get("transport"))
                    .is_some_and(|transport| !transport.is_null())
            })
        })
}

fn claude_tool_switch_settings(settings: &Value, thread: &Value) -> serde_json::Map<String, Value> {
    let project_id = thread["projectId"].as_str().unwrap_or_default();
    let mut disabled_skills = std::collections::BTreeMap::<String, String>::new();
    if let Some(list) = settings.get("disabledSkills").and_then(Value::as_array) {
        for name in list.iter().filter_map(Value::as_str) {
            disabled_skills.insert(name.to_lowercase(), name.to_owned());
        }
    }
    if let Some(overrides) = settings
        .pointer(&format!(
            "/projectSettingsOverrides/{project_id}/disabledSkills"
        ))
        .and_then(Value::as_object)
    {
        for (name, off) in overrides {
            let key = name.to_lowercase();
            if off.as_bool() == Some(true) {
                disabled_skills.entry(key).or_insert_with(|| name.clone());
            } else if off.as_bool() == Some(false) {
                disabled_skills.remove(&key);
            }
        }
    }
    if let Some(overrides) = thread
        .pointer("/toolOverrides/skills")
        .and_then(Value::as_object)
    {
        for (name, on) in overrides {
            let key = name.to_lowercase();
            if on.as_bool() == Some(false) {
                disabled_skills.entry(key).or_insert_with(|| name.clone());
            } else if on.as_bool() == Some(true) {
                disabled_skills.remove(&key);
            }
        }
    }
    let denied_servers: Vec<Value> = settings
        .get("disabledAgentMcpServers")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter(|server_name| !is_t3_mcp_server(settings, server_name))
                .map(|server_name| json!({ "serverName": server_name }))
                .collect()
        })
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    if !disabled_skills.is_empty() {
        let overrides: serde_json::Map<String, Value> = disabled_skills
            .into_values()
            .map(|name| (name, json!("off")))
            .collect();
        out.insert("skillOverrides".to_owned(), Value::Object(overrides));
    }
    if !denied_servers.is_empty() {
        out.insert("deniedMcpServers".to_owned(), Value::Array(denied_servers));
    }
    out
}

fn permission_mode(thread: &Value, auto_disabled: bool) -> &'static str {
    if thread["interactionMode"] == "plan" {
        return "plan";
    }
    match thread["runtimeMode"].as_str() {
        Some("auto-accept-edits") => "acceptEdits",
        Some("auto") if !auto_disabled => "auto",
        Some("full-access") => "bypassPermissions",
        Some("read-only") => "dontAsk",
        _ => "default",
    }
}

fn model_option<'a>(thread: &'a Value, id: &str) -> Option<&'a Value> {
    thread["modelSelection"]["options"]
        .as_array()?
        .iter()
        .find(|opt| opt["id"] == id)?
        .get("value")
}

struct Outcome {
    status: &'static str,
    detail: Option<&'static str>,
    class: Option<&'static str>,
    resume_missing: bool,
}

impl Outcome {
    fn status(status: &'static str) -> Self {
        Self {
            status,
            detail: None,
            class: None,
            resume_missing: false,
        }
    }

    fn failure(detail: &'static str) -> Self {
        Self {
            detail: Some(detail),
            ..Self::status("failed")
        }
    }

    fn result(frame: &Value) -> Self {
        if frame["is_error"] != true && frame["subtype"] == "success" {
            return Self::status("completed");
        }
        let mut errors = frame["errors"].as_array().cloned().unwrap_or_default();
        errors.push(frame["result"].clone());
        let contains = |needle: &str| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .any(|error| error.to_ascii_lowercase().contains(needle))
        };
        if contains("no conversation found") {
            return Self { resume_missing:true, ..Self::failure("Claude could not find this conversation to resume. Send the message again to start a new Claude session.") };
        }
        if frame["api_error_status"] == 429
            || frame["api_error_type"] == "rate_limit_error"
            || contains("rate limit")
            || contains("usage limit")
            || contains("hit your limit")
            || contains("quota exceeded")
        {
            return Self {
                class: Some("usage_limit"),
                ..Self::failure("Claude reached a usage limit.")
            };
        }
        if contains("not logged in") || contains("invalid api key") || contains("authentication") {
            return Self::failure("Claude could not authenticate. Check this provider's sign-in or configured credentials.");
        }
        if frame["terminal_reason"] == "interrupted" || contains("interrupt") {
            return Self::status("interrupted");
        }
        Self::failure("Claude Code reported a turn error.")
    }
}

async fn run_turn(
    state: &AppState,
    instance: &Instance,
    run: &ClaudeRun,
    thread: &Value,
    cwd: &str,
    prompt: &str,
    attachments: &Value,
    resume: Option<&str>,
    fingerprint: &str,
    output: &mut Output,
    stop: &mut watch::Receiver<bool>,
    responses: &mut mpsc::UnboundedReceiver<Value>,
    requests: &Mutex<HashMap<String, RequestKind>>,
) -> Outcome {
    if *stop.borrow() {
        return Outcome::status("interrupted");
    }
    let cwd_path = Path::new(cwd);
    if !cwd_path.is_dir() {
        return Outcome::failure("Claude's workspace directory is unavailable.");
    }
    let mode = permission_mode(thread, instance.auto_limit(cwd_path).is_some());
    let output_root = tempfile::Builder::new()
        .prefix("rs3-claude-output-")
        .tempdir()
        .ok();
    let mut command = instance.command(cwd_path);
    if let Some(root) = &output_root {
        command.env("CLAUDE_CODE_TMPDIR", root.path());
    }
    command.args([
        "--permission-mode",
        mode,
        "--include-partial-messages",
        "--replay-user-messages",
    ]);
    if mode == "bypassPermissions" {
        command.arg("--allow-dangerously-skip-permissions");
    }
    if let Some(args) = string(&instance.config, "launchArgs") {
        let Some(args) = shlex::split(args) else {
            return Outcome::failure("Claude launch arguments have an unmatched quote.");
        };
        if args.iter().any(|arg| {
            matches!(
                arg.split('=').next().unwrap_or_default(),
                "-p" | "--print"
                    | "--input-format"
                    | "--output-format"
                    | "--session-id"
                    | "--resume"
                    | "-r"
                    | "--continue"
                    | "-c"
                    | "--fork-session"
                    | "--permission-mode"
                    | "--permission-prompts"
                    | "--permission-prompt-tool"
                    | "--dangerously-skip-permissions"
                    | "--allow-dangerously-skip-permissions"
                    | "--no-session-persistence"
                    | "--"
            )
        }) {
            return Outcome::failure(
                "Claude launch arguments override session or permission flags managed by T3 Code.",
            );
        }
        command.args(args);
    }
    let model =
        string(&thread["modelSelection"], "model").filter(|s| !s.eq_ignore_ascii_case("default"));
    if let Some(model) = model {
        command
            .arg("--model")
            .arg(status::model_route(state, instance, model));
    }
    let effort = model_option(thread, "effort").and_then(Value::as_str);
    let fast = model_option(thread, "fastMode").and_then(Value::as_bool);
    let ultracode = model_option(thread, "ultracode").and_then(Value::as_bool);
    let thinking = model_option(thread, "thinking").and_then(Value::as_bool);
    let mut model_settings = claude_tool_switch_settings(&state.settings.current(), thread);
    if let Some(fast) = fast {
        command.env("CLAUDE_CODE_SDK_ENABLE_FAST_MODE", "1");
        model_settings.insert("fastMode".to_owned(), json!(fast));
    }
    if let Some(thinking) = thinking {
        model_settings.insert("alwaysThinkingEnabled".to_owned(), json!(thinking));
    }
    if let Some(ultracode) = ultracode {
        model_settings.insert("ultracode".to_owned(), json!(ultracode));
    }
    if !model_settings.is_empty() {
        command
            .arg("--settings")
            .arg(Value::Object(model_settings).to_string());
    }
    if let Some(effort @ ("low" | "medium" | "high" | "xhigh" | "max")) = effort {
        command.arg("--effort").arg(effort);
    }
    if let Some(native) = resume {
        command.arg("--resume").arg(native);
    }
    let mut wire = match Wire::spawn(&mut command) {
        Ok(wire) => wire,
        Err(error) => return Outcome::failure(error),
    };
    let initialized = tokio::select! {
        _ = stop.changed() => return Outcome::status("interrupted"),
        initialized = timeout(Duration::from_secs(30), async {
            wire.initialize().await.ok()?;
            wire.response("initialize").await
        }) => initialized.ok().flatten(),
    };
    if initialized.is_none() {
        return wire
            .terminal
            .as_ref()
            .map(Outcome::result)
            .unwrap_or_else(|| Outcome::failure("Claude Code did not initialize the session."));
    }
    if *stop.borrow() {
        return Outcome::status("interrupted");
    }
    let prompt = if effort == Some("ultrathink") {
        format!("{prompt}\n\nultrathink")
    } else {
        prompt.into()
    };
    let content = match super::attachments::prompt(state, &prompt, attachments) {
        Ok(content) => content,
        Err(error) => return Outcome::failure(error),
    };
    let frame = json!({"type":"user","session_id":"","parent_tool_use_id":null,
        "message":{"role":"user","content":content}});
    if !matches!(
        timeout(Duration::from_secs(5), wire.send(&frame)).await,
        Ok(Ok(()))
    ) {
        return Outcome::failure("Claude Code could not receive the message.");
    }

    let mut interrupt_at = None;
    let mut interrupt_sent = false;
    let mut requested_stop = *stop.borrow_and_update();
    if requested_stop {
        interrupt_at = Some(Instant::now() + Duration::from_secs(4));
    }
    let mut dirty = false;
    let mut tasks = super::tasks::Tasks::default();
    let mut primary = None;
    let mut awaiting_wake = None;
    let mut tail_tick = tokio::time::interval(Duration::from_millis(200));
    let mut flush = tokio::time::interval(Duration::from_millis(50));
    let outcome = loop {
        if requested_stop && output.acknowledged && !interrupt_sent {
            let _ = timeout(
                Duration::from_secs(1),
                wire.request("interrupt", json!({"subtype":"interrupt"})),
            )
            .await;
            interrupt_sent = true;
        }
        tokio::select! {
            _ = stop.changed(), if !requested_stop => {
                requested_stop = true;
                interrupt_at = Some(Instant::now() + Duration::from_secs(4));
            }
            _ = async { if let Some(at) = interrupt_at { tokio::time::sleep_until(at).await; }
                else { std::future::pending::<()>().await; } } => {
                let _ = wire.child.kill().await;
                break Outcome::status("interrupted");
            }
            _ = async { if let Some(at)=awaiting_wake { tokio::time::sleep_until(at).await; }
                else { std::future::pending::<()>().await; } }, if !requested_stop && !tasks.pending() => {
                break primary.take().unwrap_or_else(||Outcome::status("completed"));
            }
            _ = tail_tick.tick(), if tasks.has_tail() && output_root.is_some() && output.native.is_some() => {
                if let (Some(root),Some(native))=(&output_root,&output.native) {
                    let chunks=tasks.read_outputs(root.path(),native,false).await;
                    output.command_chunks(state,run,chunks);
                }
            }
            _ = flush.tick(), if dirty => {
                output.flush(state,run);
                dirty = false;
            }
            answer = responses.recv() => {
                let Some(answer) = answer else { continue };
                if answer["type"]=="subagent.stop" {
                    if let Some(id)=string(&answer,"subagentId").and_then(|id|tasks.stop_id(id)) {
                        let request=format!("stop-task:{}",uuid::Uuid::new_v4());
                        let _=timeout(Duration::from_secs(2),wire.request(&request,json!({"subtype":"stop_task","task_id":id}))).await;
                    }
                    continue;
                }
                if answer["type"]=="claude-steer" {
                    let msg=json!({"type":"user","uuid":answer["uuid"],"session_id":"","parent_tool_use_id":null,
                        "message":{"role":"user","content":answer["content"]}});
                    if !matches!(timeout(Duration::from_secs(5),wire.send(&msg)).await,Ok(Ok(()))) {
                        break Outcome::failure("Claude Code could not receive the steering message.");
                    }
                    continue;
                }
                if let Some(id) = string(&answer,"requestId") {
                    if let Some(mut pending) = output.pending.remove(id) {
                        let response = pending.answer(&answer);
                        let sent = timeout(Duration::from_secs(3),wire.send(&response)).await;
                        if !matches!(sent,Ok(Ok(()))) {
                            pending.settle(state,run,"cancelled",None);
                            break Outcome::failure("Claude Code closed the approval channel.");
                        }
                        pending.settle(state,run,"resolved",Some(&answer));
                        if matches!(pending.kind, RequestKind::Elicitation { .. })
                            && answer["decision"] == "acceptForSession"
                        {
                            if let Some(key) = elicitation_key(run, &pending.tool) {
                                state.claude.elicitation_grants.lock().unwrap().insert(key);
                            }
                        }
                    }
                }
            }
            line = wire.lines.next_line() => {
                let Ok(Some(line)) = line else {
                    break if requested_stop { Outcome::status("interrupted") } else { primary.take().unwrap_or_else(||Outcome::failure("Claude Code exited before reporting a turn result.")) };
                };
                let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
                if tasks.event(state,run,output.native.as_deref(),&frame) {
                    if primary.is_some() && !tasks.pending() {
                        awaiting_wake=Some(Instant::now()+Duration::from_secs(30));
                    }
                    if frame["subtype"]=="task_notification" {
                        if let (Some(root),Some(native))=(&output_root,&output.native) {
                            let chunks=tasks.read_outputs(root.path(),native,true).await;
                            output.command_chunks(state,run,chunks);
                        }
                    }
                    continue;
                }
                dirty |= tasks.child_frame(state,run,output.native.as_deref(),&frame);
                match frame["type"].as_str() {
                    Some("system") if frame["subtype"] == "init" => {
                        if let Some(native) = string(&frame,"session_id").filter(|id| uuid::Uuid::parse_str(id).is_ok()) {
                            if output.native.is_none() {
                                if state.db.claude_attach(run,native,fingerprint,cwd,string(&frame,"model").or(model)).is_err() {
                                    break Outcome::failure("Could not save the Claude session.");
                                }
                                output.native = Some(native.into());
                                output.acknowledged = true;
                                publish_thread(state,&run.thread);
                            }
                        }
                    }
                    Some("result") => {
                        if !requested_stop && output.text.is_empty() && frame["is_error"] != true {
                            if let Some(reply) = frame["result"].as_str().filter(|s| !s.is_empty()) {
                                output.text.entry(("result".into(),0)).or_default().set_snapshot(reply);
                            }
                        }
                        if requested_stop { break Outcome::status("interrupted"); }
                        let result=Outcome::result(&frame);
                        if !tasks.pending() || result.status!="completed" { break result; }
                        primary=Some(result);
                        output.flush(state,run);
                        let _=state.db.claude_wait_background(run);
                        publish_shell(state,&run.thread,state.db.max_sequence());
                        publish_thread(state,&run.thread);
                    }
                    Some("rate_limit_event") => status::rate_event(state,instance,&frame["rate_limit_info"]),
                    Some("control_request") => {
                        if let Some(response) = elicitation_auto(state, run, &frame) {
                            let _ = timeout(Duration::from_secs(2), wire.send(&response)).await;
                            continue;
                        }
                        if let Some(pending) = Pending::new(run,output.native.as_deref(),&frame) {
                            if requested_stop {
                                let _ = timeout(Duration::from_secs(2),wire.send(&pending.answer(&json!({"decision":"cancel"})))).await;
                            } else if !output.pending.contains_key(&pending.id) {
                                if state.db.claude_request(run,&pending.request,pending.card.clone()).is_err() {
                                    break Outcome::failure("Could not save the Claude approval request.");
                                }
                                requests.lock().unwrap().insert(pending.id.clone(),pending.kind.clone());
                                output.pending.insert(pending.id.clone(),pending);
                                publish_shell(state,&run.thread,state.db.max_sequence());
                                publish_thread(state,&run.thread);
                            }
                        } else if let Some(id) = string(&frame,"request_id") {
                            let _ = timeout(Duration::from_secs(2),wire.send(&json!({"type":"control_response","response":{"subtype":"error","request_id":id,
                                "error":"This Claude control request is unavailable."}}))).await;
                        }
                    }
                    Some("control_cancel_request") => {
                        if let Some(id) = string(&frame,"request_id") {
                            let id = format!("claude-request:{}:{id}",run.run);
                            requests.lock().unwrap().remove(&id);
                            if let Some(mut pending) = output.pending.remove(&id) { pending.settle(state,run,"cancelled",None); }
                        }
                    }
                    _ => { dirty |= output.event(state,run,&frame); }
                }
            }
        }
    };
    if let (Some(root), Some(native)) = (&output_root, &output.native) {
        let chunks = tasks.read_outputs(root.path(), native, true).await;
        output.command_chunks(state, run, chunks);
    }
    tasks.settle(state, run, output.native.as_deref(), outcome.status);
    drop(wire.stdin);
    let _ = timeout(Duration::from_secs(2), wire.child.wait()).await;
    outcome
}

#[derive(Default)]
struct TextBlock {
    text: String,
    dirty: bool,
    completed: bool,
}

impl TextBlock {
    fn append(&mut self, text: &str) {
        if !self.completed {
            self.text.push_str(text);
            self.dirty = true;
        }
    }

    fn set_snapshot(&mut self, text: &str) {
        self.text = text.into();
        self.completed = true;
        self.dirty = true;
    }
}

struct Tool {
    kind: &'static str,
    fields: Value,
}

#[derive(Default)]
struct Output {
    acknowledged: bool,
    native: Option<String>,
    message: String,
    snapshot_indexes: HashMap<(String, bool), usize>,
    text: BTreeMap<(String, u64), TextBlock>,
    reasoning: BTreeMap<(String, u64), TextBlock>,
    tools: HashMap<String, Tool>,
    seen_tools: HashSet<String>,
    pending: HashMap<String, Pending>,
}

impl Output {
    fn event(&mut self, state: &AppState, run: &ClaudeRun, frame: &Value) -> bool {
        match frame["type"].as_str() {
            Some("stream_event") if frame["parent_tool_use_id"].is_null() => {
                let event = &frame["event"];
                let index = event["index"].as_u64().unwrap_or(0);
                let key = (self.message.clone(), index);
                match event["type"].as_str() {
                    Some("message_start") => {
                        self.message = string(&event["message"], "id").unwrap_or("stream").into();
                    }
                    Some("content_block_start" | "content_block_delta") => {
                        let fields = if event["type"] == "content_block_start" {
                            &event["content_block"]
                        } else {
                            &event["delta"]
                        };
                        if let Some(text) = fields["text"].as_str() {
                            self.text.entry(key).or_default().append(text);
                        } else if let Some(text) = fields["thinking"].as_str() {
                            self.reasoning.entry(key).or_default().append(text);
                        }
                    }
                    _ => {}
                }
                true
            }
            Some("assistant") if frame["parent_tool_use_id"].is_null() => {
                let message = &frame["message"];
                let id = string(message, "id")
                    .or_else(|| string(frame, "uuid"))
                    .unwrap_or("assistant");
                for block in message["content"].as_array().into_iter().flatten() {
                    let is_reasoning = block["type"] == "thinking";
                    if let Some(text) =
                        block[if is_reasoning { "thinking" } else { "text" }].as_str()
                    {
                        let index = self
                            .snapshot_indexes
                            .entry((id.into(), is_reasoning))
                            .or_default();
                        let target = if is_reasoning {
                            &mut self.reasoning
                        } else {
                            &mut self.text
                        };
                        if target
                            .iter()
                            .any(|((message, _), b)| message == id && b.completed && b.text == text)
                        {
                            continue;
                        }
                        let partials: Vec<_> = target
                            .keys()
                            .filter(|(message, _)| message == id)
                            .map(|(_, i)| *i)
                            .collect();
                        let ordinal = partials.get(*index).copied().unwrap_or_else(|| {
                            partials.last().map_or(*index as u64, |last| *last + 1)
                        });
                        target
                            .entry((id.into(), ordinal))
                            .or_default()
                            .set_snapshot(text);
                        *index += 1;
                    } else if block["type"] == "tool_use" {
                        self.tool_started(state, run, block);
                    }
                }
                true
            }
            Some("user") => {
                for block in frame["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        if let Some(id) = string(block, "tool_use_id") {
                            if let Some(mut tool) = self.tools.remove(id) {
                                if tool.kind == "command_execution" {
                                    tool.fields["output"] = json!(tool_output(&block["content"]));
                                    tool.fields["outputIndicatesFailure"] =
                                        json!(block["is_error"] == true);
                                }
                                self.tool_item(
                                    state,
                                    run,
                                    id,
                                    &tool,
                                    if block["is_error"] == true {
                                        "failed"
                                    } else {
                                        "completed"
                                    },
                                );
                            }
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn tool_started(&mut self, state: &AppState, run: &ClaudeRun, block: &Value) {
        let Some(id) = string(block, "id") else {
            return;
        };
        let Some(name) = string(block, "name") else {
            return;
        };
        if !self.seen_tools.insert(id.into()) {
            return;
        }
        let input = &block["input"];
        let (kind, fields) = match name {
            "Bash" => (
                "command_execution",
                json!({"input":input["command"].as_str().unwrap_or_default()}),
            ),
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => (
                "file_change",
                json!({"fileName":string(input,"file_path").or_else(||string(input,"notebook_path")).unwrap_or("File")}),
            ),
            "Glob" | "Grep" => (
                "file_search",
                json!({"pattern":input["pattern"].as_str().unwrap_or_default()}),
            ),
            "ExitPlanMode" if string(input, "plan").is_some() => (
                "proposed_plan",
                json!({"planId":format!("claude-plan:{}:{id}",run.run),"markdown":input["plan"],"streaming":false}),
            ),
            "AskUserQuestion" => return,
            "TodoWrite" => {
                let steps = todo_steps(input);
                let _ = state.db.claude_item(
                    run,
                    run.item(
                        &format!("claude-todo:{}:{id}", run.run),
                        self.native.as_deref(),
                        "completed",
                        json!({"type":"todo_list","planId":format!("claude-plan:{}:{id}", run.run),"steps":steps}),
                    ),
                );
                (
                    "system_notice",
                    json!({"message":"Claude updated the todo list."}),
                )
            }
            _ => (
                "system_notice",
                json!({"message":format!("Claude tool: {name}")}),
            ),
        };
        let mut tool = Tool { kind, fields };
        tool.fields["type"] = json!(kind);
        tool.fields["title"] = json!(name);
        self.tool_item(state, run, id, &tool, "running");
        self.tools.insert(id.into(), tool);
    }

    fn command_chunks(&mut self, state: &AppState, run: &ClaudeRun, chunks: Vec<(String, String)>) {
        let mut changed = false;
        for (id, chunk) in chunks {
            if let Some(tool) = self
                .tools
                .get_mut(&id)
                .filter(|tool| tool.kind == "command_execution")
            {
                let mut text = tool.fields["output"].as_str().unwrap_or("").to_owned();
                text.push_str(&chunk);
                if text.len() > 256 * 1024 {
                    let offset = text.ceil_char_boundary(text.len() - 256 * 1024);
                    text.drain(..offset);
                }
                tool.fields["output"] = json!(text);
                let mut item = run.item(
                    &format!("claude-tool:{}:{id}", run.run),
                    self.native.as_deref(),
                    "running",
                    tool.fields.clone(),
                );
                item["nativeItemRef"] = json!({"driver":DRIVER,"nativeId":id,"strength":"strong"});
                let _ = state.db.claude_item(run, item);
                changed = true;
            }
        }
        if changed {
            publish_thread(state, &run.thread);
        }
    }

    fn tool_item(&self, state: &AppState, run: &ClaudeRun, id: &str, tool: &Tool, status: &str) {
        let mut item = run.item(
            &format!("claude-tool:{}:{id}", run.run),
            self.native.as_deref(),
            status,
            tool.fields.clone(),
        );
        item["nativeItemRef"] = json!({"driver":DRIVER,"nativeId":id,"strength":"strong"});
        let _ = state.db.claude_item(run, item);
    }

    fn flush(&mut self, state: &AppState, run: &ClaudeRun) {
        for (is_reasoning, blocks) in [(false, &mut self.text), (true, &mut self.reasoning)] {
            for ((message, index), block) in blocks {
                if !block.dirty || block.text.is_empty() {
                    continue;
                }
                let kind = if is_reasoning {
                    "reasoning"
                } else {
                    "assistant_message"
                };
                let id = format!("claude-{kind}:{}:{message}:{index}", run.run);
                let mut fields =
                    json!({"type":kind,"text":block.text,"streaming":!block.completed});
                if !is_reasoning {
                    fields["messageId"] = json!(format!("message:{id}"));
                }
                let _ = state.db.claude_item(
                    run,
                    run.item(
                        &id,
                        self.native.as_deref(),
                        if block.completed {
                            "completed"
                        } else {
                            "running"
                        },
                        fields,
                    ),
                );
                block.dirty = false;
            }
        }
        publish_thread(state, &run.thread);
    }

    fn settle(&mut self, state: &AppState, run: &ClaudeRun, status: &str) {
        for block in self.text.values_mut().chain(self.reasoning.values_mut()) {
            if !block.completed {
                block.completed = true;
                block.dirty = true;
            }
        }
        self.flush(state, run);
        for (id, tool) in std::mem::take(&mut self.tools) {
            self.tool_item(
                state,
                run,
                &id,
                &tool,
                if status == "completed" {
                    "completed"
                } else {
                    "cancelled"
                },
            );
        }
        for (_, mut pending) in std::mem::take(&mut self.pending) {
            pending.settle(state, run, "cancelled", None);
        }
    }
}

fn tool_output(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.chars().take(16384).collect();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .flat_map(|text| text.chars().chain(std::iter::once('\n')))
        .take(16384)
        .collect()
}

struct Pending {
    id: String,
    native: String,
    tool: Value,
    kind: RequestKind,
    request: Value,
    card: Value,
}

impl Pending {
    fn new(run: &ClaudeRun, native: Option<&str>, frame: &Value) -> Option<Self> {
        let tool = &frame["request"];
        let native_id = string(frame, "request_id")?;
        if tool["subtype"] == "elicitation" {
            return elicitation(run, native, native_id, tool);
        }
        if tool["subtype"] != "can_use_tool" {
            return None;
        }
        let name = string(tool, "tool_name")?;
        let id = format!("claude-request:{}:{native_id}", run.run);
        let suggestions = session_permissions(tool);
        let (kind, request_kind, fields) = if name == "AskUserQuestion" {
            let questions: Vec<_> = tool["input"]["questions"].as_array().into_iter().flatten()
                .filter_map(|q| {
                    let question = string(q,"question")?;
                    let options: Vec<_> = q["options"].as_array().into_iter().flatten().filter_map(|o| {
                        let label = string(o,"label")?;
                        Some(json!({"label":label,"description":string(o,"description").unwrap_or(label),"value":label}))
                    }).collect();
                    Some(json!({"id":question,"question":question,"header":string(q,"header").unwrap_or("Claude"),
                        "options":options,"multiSelect":q["multiSelect"] == true}))
                }).collect();
            (
                RequestKind::Question,
                "user_input",
                json!({"type":"user_input_request","questions":questions,"requestId":id}),
            )
        } else {
            let kind = match name {
                "Bash" => "command",
                "Read" | "Glob" | "Grep" => "file-read",
                "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "file-change",
                _ => "permission",
            };
            let mut options = vec![json!({"decision":"accept","label":"Allow once"})];
            if !suggestions.is_empty() {
                options.push(json!({"decision":"acceptForSession","label":"Allow for session"}));
            }
            options.push(json!({"decision":"decline","label":"Decline"}));
            options.push(json!({"decision":"cancel","label":"Cancel"}));
            let input = &tool["input"];
            let prompt = string(input, "command")
                .or_else(|| string(input, "file_path"))
                .unwrap_or(name);
            (
                RequestKind::Approval {
                    remember: !suggestions.is_empty(),
                },
                kind,
                json!({"type":"approval_request",
                "requestId":id,"requestKind":kind,"title":name,"prompt":prompt,"options":options}),
            )
        };
        let request = json!({"id":id,"nodeId":run.node,"providerTurnId":native.map(|_| &run.turn),
            "nativeRequestRef":{"driver":DRIVER,"nativeId":native_id,"strength":"strong"},
            "kind":request_kind,"status":"pending","createdAt":now(),"resolvedAt":null,
            "responseCapability":{"type":"live","providerSessionId":run.session,"supportsFeedback":true}});
        let card = run.item(&format!("item:{id}"), native, "waiting", fields);
        Some(Self {
            id,
            native: native_id.into(),
            tool: tool.clone(),
            kind,
            request,
            card,
        })
    }

    fn answer(&self, answer: &Value) -> Value {
        let decision = answer["decision"].as_str();
        let tool_id = &self.tool["tool_use_id"];
        if let RequestKind::Elicitation { content } = &self.kind {
            let response = match decision {
                Some("accept" | "acceptForSession") => json!({"action":"accept","content":content}),
                Some("decline") => json!({"action":"decline"}),
                _ => json!({"action":"cancel"}),
            };
            return json!({"type":"control_response","response":{"subtype":"success","request_id":self.native,"response":response}});
        }
        let mut response = if matches!(self.kind, RequestKind::Question)
            && answer["answers"].is_object()
        {
            let mut input = self.tool["input"].clone();
            let answers: serde_json::Map<String, Value> = answer["answers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(question, value)| {
                    let text = match value {
                        Value::String(text) => text.clone(),
                        Value::Array(values) => values
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", "),
                        Value::Null => String::new(),
                        value => value.to_string(),
                    };
                    (question.clone(), json!(text))
                })
                .collect();
            input["answers"] = Value::Object(answers);
            json!({"behavior":"allow","updatedInput":input})
        } else if matches!(decision, Some("accept" | "acceptForSession")) {
            let mut allow = json!({"behavior":"allow","updatedInput":self.tool["input"],
                "decisionClassification":if decision == Some("acceptForSession") {"user_permanent"} else {"user_temporary"}});
            if decision == Some("acceptForSession") {
                allow["updatedPermissions"] = json!(session_permissions(&self.tool));
            }
            allow
        } else {
            let message =
                string(answer, "feedback").unwrap_or("The user declined this tool request.");
            json!({"behavior":"deny","message":message,"decisionClassification":"user_reject",
                "interrupt":decision == Some("cancel")})
        };
        if tool_id.is_string() {
            response["toolUseID"] = tool_id.clone();
        }
        json!({"type":"control_response","response":{"subtype":"success","request_id":self.native,"response":response}})
    }

    fn settle(&mut self, state: &AppState, run: &ClaudeRun, status: &str, answer: Option<&Value>) {
        let now = now();
        self.request["status"] = json!(status);
        self.request["resolvedAt"] = json!(now);
        self.card["status"] = json!(if status == "resolved" {
            "completed"
        } else {
            "cancelled"
        });
        self.card["completedAt"] = json!(now);
        self.card["updatedAt"] = json!(now);
        if let Some(answer) = answer {
            for key in ["decision", "feedback", "answers"] {
                if !answer[key].is_null() {
                    self.request[key] = answer[key].clone();
                }
            }
        }
        let _ = state
            .db
            .claude_request(run, &self.request, self.card.clone());
        publish_shell(state, &run.thread, state.db.max_sequence());
        publish_thread(state, &run.thread);
    }
}

fn todo_steps(input: &Value) -> Vec<Value> {
    input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, todo)| {
            let text = string(todo, "content")?;
            let status = match todo["status"].as_str() {
                Some("completed") => "completed",
                Some("in_progress") => "running",
                _ => "pending",
            };
            Some(json!({"id":format!("todo-{index}"),"text":text,"status":status}))
        })
        .collect()
}

fn elicitation_key(run: &ClaudeRun, request: &Value) -> Option<String> {
    Some(format!(
        "{}\0{}\0{}",
        run.thread,
        string(request, "mcp_server_name")?,
        string(request, "message")?
    ))
}

fn elicitation_content(request: &Value) -> Option<Value> {
    if request["mode"] == "url" {
        return None;
    }
    let schema = request.get("requested_schema")?;
    if schema["type"] != "object" && !schema["properties"].is_object() {
        return None;
    }
    let properties = schema["properties"].as_object();
    let required: HashSet<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut content = serde_json::Map::new();
    for (name, field) in properties.into_iter().flatten() {
        if let Some(default) = field.get("default") {
            content.insert(name.clone(), default.clone());
        } else if required.contains(name.as_str()) {
            return None;
        }
    }
    Some(Value::Object(content))
}

fn elicitation_response(id: &str, action: &str, content: Option<&Value>) -> Value {
    let mut response = json!({"action": action});
    if let Some(content) = content {
        response["content"] = content.clone();
    }
    json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}})
}

fn elicitation_auto(state: &AppState, run: &ClaudeRun, frame: &Value) -> Option<Value> {
    let request = &frame["request"];
    if request["subtype"] != "elicitation" {
        return None;
    }
    let id = string(frame, "request_id")?;
    let Some(content) = elicitation_content(request) else {
        return Some(elicitation_response(id, "cancel", None));
    };
    elicitation_key(run, request)
        .filter(|key| {
            state
                .claude
                .elicitation_grants
                .lock()
                .unwrap()
                .contains(key)
        })
        .map(|_| elicitation_response(id, "accept", Some(&content)))
}

fn elicitation(
    run: &ClaudeRun,
    native: Option<&str>,
    native_id: &str,
    request: &Value,
) -> Option<Pending> {
    let content = elicitation_content(request)?;
    let id = format!("claude-request:{}:{native_id}", run.run);
    let prompt = string(request, "message").unwrap_or("An MCP server needs your approval.");
    let app = string(request, "display_name")
        .or_else(|| string(request, "title"))
        .or_else(|| string(request, "mcp_server_name"));
    let mut fields = json!({"type":"approval_request","requestId":id,"requestKind":"mcp-elicitation",
    "title":string(request,"title").unwrap_or("MCP request"),"prompt":prompt,
    "options":[
        {"decision":"cancel","label":"Cancel"},
        {"decision":"decline","label":"Decline"},
        {"decision":"acceptForSession","label":"Always allow this session"},
        {"decision":"accept","label":"Approve"}
    ]});
    if let Some(app) = app {
        fields["appName"] = json!(app);
    }
    Some(Pending {
        id: id.clone(),
        native: native_id.into(),
        tool: request.clone(),
        kind: RequestKind::Elicitation { content },
        request: json!({"id":id,"nodeId":run.node,"providerTurnId":native.map(|_| &run.turn),
            "nativeRequestRef":{"driver":DRIVER,"nativeId":native_id,"strength":"strong"},
            "kind":"mcp-elicitation","status":"pending","createdAt":now(),"resolvedAt":null,
            "responseCapability":{"type":"live","providerSessionId":run.session}}),
        card: run.item(&format!("item:{id}"), native, "waiting", fields),
    })
}

fn session_permissions(tool: &Value) -> Vec<Value> {
    tool["permission_suggestions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|suggestion| suggestion["type"] == "addRules" && suggestion["behavior"] == "allow")
        .map(|suggestion| {
            let mut update = suggestion.clone();
            update["destination"] = json!("session");
            update
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::Auth, bootstrap::Bootstrap, db::Database, settings::SettingsStore};

    const STREAM: &str = include_str!("../../../../../apps/server/src/orchestration-v2/testkit/fixtures/claude_auto_mode/claude_transcript.ndjson");
    const PERMISSION: &str = include_str!("../../../../../apps/server/src/orchestration-v2/testkit/fixtures/tool_call_read_only_on_request/claude_transcript.ndjson");
    const LIMIT: &str = include_str!("../../../../../apps/server/src/orchestration-v2/testkit/fixtures/usage_limit/claude_transcript.ndjson");

    fn frames(recording: &str) -> impl Iterator<Item = Value> + '_ {
        recording
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|record| record["type"] == "emit_inbound")
            .map(|record| record["frame"].clone())
    }

    fn fixture() -> (tempfile::TempDir, AppState, ClaudeRun) {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory();
        let time = now();
        db.create_thread(&json!({"id":"thread","projectId":"project","providerInstanceId":DRIVER,
            "modelSelection":{"instanceId":DRIVER,"model":"default"},"runtimeMode":"approval-required"}),"create",&time).unwrap();
        let (_, ordinal, run) = db
            .add_claude_user_message(
                "thread", "prompt", "hello", "dispatch", &time, DRIVER, None, None, None,
            )
            .unwrap();
        let run = ClaudeRun {
            node: format!("node:run:run%3Athread%3Athread%3Aordinal%3A{ordinal}:root"),
            run,
            ordinal,
            thread: "thread".into(),
            provider: DRIVER.into(),
            session: "session".into(),
            turn: "turn".into(),
            opened_at: time,
        };
        let bootstrap = serde_json::from_value::<Bootstrap>(json!({"t3Home":temp.path()})).unwrap();
        let auth = Auth::load(temp.path(), None).unwrap();
        let settings = SettingsStore::load(temp.path()).unwrap();
        let t3_home = temp.path().to_path_buf();
        (
            temp,
            AppState::new(bootstrap, t3_home, db, auth, settings, None),
            run,
        )
    }

    #[test]
    fn replays_stream_into_persisted_messages_and_resumes_only_in_own_home() {
        let (_temp, state, run) = fixture();
        let mut output = Output::default();
        let mut intermediate = false;
        let mut expected = String::new();
        for frame in frames(STREAM) {
            if frame["type"] == "system" && frame["subtype"] == "init" {
                let native = frame["session_id"].as_str().unwrap();
                state
                    .db
                    .claude_attach(&run, native, "rs3:first", ".", Some("model"))
                    .unwrap();
                output.native = Some(native.into());
            }
            if frame["type"] == "result" {
                assert_eq!(Outcome::result(&frame).status, "completed");
                expected = frame["result"].as_str().unwrap().to_owned();
            }
            output.event(&state, &run, &frame);
            output.flush(&state, &run);
            intermediate |= state.db.thread_projection("thread").unwrap()["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["streaming"] == true);
        }
        let native = output.native.clone().unwrap();
        output.settle(&state, &run, "completed");
        state
            .db
            .claude_finish(&run, "completed", None, None, None)
            .unwrap();
        let projection = state.db.thread_projection("thread").unwrap();
        let replies: Vec<_> = projection["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect();
        assert_eq!(replies.len(), 1);
        assert!(intermediate);
        assert_eq!(replies[0]["text"], expected);
        assert_eq!(replies[0]["streaming"], false);
        assert_eq!(projection["runs"][0]["status"], "completed");
        assert_eq!(projection["providerSessions"][0]["status"], "stopped");
        assert_eq!(
            state.db.claude_resume("thread", DRIVER, "rs3:first"),
            Some(native)
        );
        assert_eq!(state.db.claude_resume("thread", DRIVER, "rs3:other"), None);
        assert_eq!(
            state.db.claude_message_run("thread", "prompt").unwrap().2,
            run.run
        );
    }

    #[test]
    fn recorded_approval_keeps_native_identity_and_is_cancelled_on_stop() {
        let (_temp, state, run) = fixture();
        let recorded = frames(PERMISSION)
            .find(|frame| frame["type"] == "permission.request")
            .unwrap();
        let tool = recorded
            .get("input")
            .or_else(|| recorded.get("toolInput"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"command":"echo hello"}));
        let frame = json!({"type":"control_request","request_id":"native-request","request":{
            "subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"native-tool","input":tool,
            "permission_suggestions":[{"type":"addRules","rules":[],"behavior":"allow","destination":"localSettings"},
                {"type":"setMode","mode":"bypassPermissions","destination":"session"}]
        }});
        let mut pending = Pending::new(&run, None, &frame).unwrap();
        let response = pending.answer(&json!({"decision":"acceptForSession"}));
        assert_eq!(response["response"]["request_id"], "native-request");
        assert_eq!(response["response"]["response"]["updatedInput"], tool);
        assert_eq!(
            response["response"]["response"]["updatedPermissions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            response["response"]["response"]["updatedPermissions"][0]["destination"],
            "session"
        );
        assert_eq!(
            pending.answer(&json!({"decision":"cancel"}))["response"]["response"]["interrupt"],
            true
        );
        state
            .db
            .claude_request(&run, &pending.request, pending.card.clone())
            .unwrap();
        assert_eq!(
            state.db.thread_shell("thread").unwrap()["pendingRuntimeRequest"]["id"],
            pending.id
        );
        pending.settle(&state, &run, "cancelled", None);
        state
            .db
            .claude_finish(&run, "interrupted", None, None, None)
            .unwrap();
        let projection = state.db.thread_projection("thread").unwrap();
        assert_eq!(projection["runtimeRequests"][0]["status"], "cancelled");
        assert_eq!(projection["turnItems"][1]["status"], "cancelled");
        assert_eq!(projection["runs"][0]["status"], "interrupted");
        assert!(state.db.thread_shell("thread").unwrap()["pendingRuntimeRequest"].is_null());
    }

    #[test]
    fn restart_expires_only_rust_claude_work_and_keeps_native_resume() {
        let (_temp, state, mut run) = fixture();
        run.session = "claude-session:restore".into();
        run.turn = "claude-turn:restore".into();
        let native = "e46e9bb8-fb4c-4a01-9a2c-f689f38daefe";
        state
            .db
            .claude_attach(&run, native, "rs3:first", ".", None)
            .unwrap();
        let mut output = Output::default();
        output
            .text
            .entry(("message".into(), 0))
            .or_default()
            .append("partial");
        output.flush(&state, &run);
        state.db.claude_recover().unwrap();
        let projection = state.db.thread_projection("thread").unwrap();
        assert_eq!(projection["runs"][0]["status"], "interrupted");
        assert_eq!(projection["providerTurns"][0]["status"], "interrupted");
        assert_eq!(
            projection["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "assistant")
                .unwrap()["streaming"],
            false
        );
        assert_eq!(
            state
                .db
                .claude_resume("thread", DRIVER, "rs3:first")
                .as_deref(),
            Some(native)
        );
    }

    #[test]
    fn recorded_gateway_throttling_has_a_typed_failure() {
        let frame = frames(LIMIT)
            .find(|frame| frame["type"] == "result")
            .unwrap();
        let outcome = Outcome::result(&frame);
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.class, Some("usage_limit"));
    }

    #[test]
    fn todo_write_and_elicitation_become_live_thread_items() {
        let (_temp, state, run) = fixture();
        let mut output = Output::default();
        output.tool_started(
            &state,
            &run,
            &json!({"id":"todo-1","name":"TodoWrite","input":{"todos":[
                {"content":"Write tests","status":"in_progress"},
                {"content":"Ship","status":"pending"}
            ]}}),
        );
        let items = state.db.thread_projection("thread").unwrap()["turnItems"]
            .as_array()
            .unwrap()
            .clone();
        let todo = items
            .iter()
            .find(|item| item["type"] == "todo_list")
            .unwrap();
        assert_eq!(todo["steps"][0]["status"], "running");
        assert_eq!(todo["steps"][1]["text"], "Ship");

        let frame = json!({"type":"control_request","request_id":"elicit-1","request":{
            "subtype":"elicitation","mcp_server_name":"deploys","message":"Deploy web to production?",
            "mode":"form","requested_schema":{"type":"object","properties":{}},"display_name":"Deploy"
        }});
        let pending = Pending::new(&run, None, &frame).unwrap();
        assert_eq!(pending.request["kind"], "mcp-elicitation");
        assert_eq!(pending.card["appName"], "Deploy");
        let accepted = pending.answer(&json!({"decision":"accept"}));
        assert_eq!(accepted["response"]["response"]["action"], "accept");
        assert_eq!(accepted["response"]["response"]["content"], json!({}));
        let cancelled = Pending::new(
            &run,
            None,
            &json!({"request_id":"elicit-2","request":{"subtype":"elicitation","mode":"url","mcp_server_name":"auth","message":"Sign in"}}),
        );
        assert!(cancelled.is_none());
        assert_eq!(
            elicitation_auto(
                &state,
                &run,
                &json!({"request_id":"elicit-2","request":{"subtype":"elicitation","mode":"url","mcp_server_name":"auth","message":"Sign in"}})
            )
            .unwrap()["response"]["response"]["action"],
            "cancel"
        );
    }

    #[test]
    fn queued_claude_turns_can_be_reordered_and_cancelled() {
        let (_temp, state, _run) = fixture();
        let state = std::sync::Arc::new(state);
        let first = state
            .db
            .add_claude_user_message(
                "thread",
                "queued-1",
                "later",
                "q1",
                &now(),
                DRIVER,
                None,
                None,
                Some(1),
            )
            .unwrap();
        let second = state
            .db
            .add_claude_user_message(
                "thread",
                "queued-2",
                "sooner",
                "q2",
                &now(),
                DRIVER,
                None,
                None,
                Some(2),
            )
            .unwrap();
        command(&state, &json!({"type":"thread.stop","threadId":"thread"}))
            .unwrap()
            .unwrap();
        command(
            &state,
            &json!({"type":"queued-run.reorder","threadId":"thread","runId":second.2,"beforeRunId":first.2}),
        )
        .unwrap()
        .unwrap();
        let queued = state.db.claude_queued("thread");
        assert_eq!(queued[0].0["id"], second.2);
        command(
            &state,
            &json!({"type":"queued-run.cancel","threadId":"thread","runId":first.2}),
        )
        .unwrap()
        .unwrap();
        let remaining = state.db.claude_queued("thread");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0["id"], second.2);
        assert_eq!(
            state.db.thread_projection("thread").unwrap()["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|run| run["id"] == first.2)
                .unwrap()["status"],
            "cancelled"
        );
    }

    #[test]
    fn maps_runtime_modes_onto_claude_permission_modes() {
        assert_eq!(
            permission_mode(&json!({"runtimeMode":"full-access"}), false),
            "bypassPermissions"
        );
        assert_eq!(
            permission_mode(&json!({"runtimeMode":"auto"}), true),
            "default"
        );
        assert_eq!(
            permission_mode(
                &json!({"interactionMode":"plan","runtimeMode":"auto"}),
                false
            ),
            "plan"
        );
        assert_eq!(
            permission_mode(&json!({"runtimeMode":"read-only"}), false),
            "dontAsk"
        );
    }

    #[test]
    fn builds_claude_tool_switch_settings_for_skills_and_denied_mcp_servers() {
        let settings = json!({
            "disabledSkills": ["grill-me", "Plan"],
            "mcpServers": { "t3-global": { "enabled": true } },
            "disabledAgentMcpServers": ["linear", "t3-global", "t3-project", "agent-only"],
            "projectSettingsOverrides": {
                "p1": {
                    "disabledSkills": { "plan": false, "fmt": true },
                    "mcpServers": {
                        "t3-project": { "transport": { "type": "http", "url": "https://example.com" } },
                        "agent-only": { "enabled": false }
                    }
                }
            }
        });
        let thread = json!({
            "projectId": "p1",
            "toolOverrides": {
                "skills": { "GRILL-ME": true, "deploy": false }
            }
        });
        let result = claude_tool_switch_settings(&settings, &thread);
        assert_eq!(
            result["skillOverrides"],
            json!({ "deploy": "off", "fmt": "off" })
        );
        assert_eq!(
            result["deniedMcpServers"],
            json!([{ "serverName": "linear" }, { "serverName": "agent-only" }])
        );
        assert!(claude_tool_switch_settings(&json!({}), &json!({})).is_empty());
    }
}
