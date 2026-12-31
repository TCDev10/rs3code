//! Turn execution for Cursor, fx, OpenCode, Antigravity, Kiro, Pi, Muse and ACP registry agents.

use super::process::write_line;
use super::{acp_live, projection::Projection};
use super::{instance_config, OTHER_DRIVERS};
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};

pub fn handles_driver(driver: &str) -> bool {
    OTHER_DRIVERS.contains(&driver)
}

pub fn driver_for_instance(state: &AppState, instance_id: &str) -> String {
    let settings = state.settings.current();
    if let Some(driver) = settings["providerInstances"][instance_id]["driver"].as_str() {
        return driver.to_string();
    }
    match instance_id {
        "cursor" | "fx" | "opencode" | "antigravity" | "kiro" | "pi" | "muse" => {
            instance_id.to_string()
        }
        other if other.starts_with("acp:") || other.contains("acp") => "acpRegistry".into(),
        _ => instance_id.to_string(),
    }
}

/// Records shell commands run by Cursor, fx, OpenCode, Antigravity, Kiro, Pi, Muse and ACP
/// registry agents as command_execution turn items, so subscribeCommandOutput can tail them
/// like the Codex and Claude command items.
#[allow(dead_code)]
pub(crate) struct CommandRecorder {
    state: Arc<AppState>,
    thread: String,
    driver: String,
    commands: std::sync::Mutex<std::collections::HashMap<String, Value>>,
}

#[allow(dead_code)]
impl CommandRecorder {
    pub(crate) fn new(state: &Arc<AppState>, thread: &str, driver: &str) -> Self {
        Self {
            state: Arc::clone(state),
            thread: thread.to_owned(),
            driver: driver.to_owned(),
            commands: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn active_run(&self) -> Option<String> {
        let projection = self.state.db.thread_projection(&self.thread)?;
        projection
            .get("runs")?
            .as_array()?
            .iter()
            .rev()
            .find(|run| {
                matches!(
                    run.get("status").and_then(Value::as_str),
                    Some("starting" | "running" | "waiting")
                )
            })
            .and_then(|run| run.get("id").and_then(Value::as_str))
            .map(str::to_owned)
    }

    /// Updates one command. A command is created once its text is known; later updates
    /// for unknown ids are ignored.
    pub(crate) fn update(
        &self,
        id: &str,
        command: Option<&str>,
        output: Option<&str>,
        append: Option<&str>,
        exit_code: Option<i64>,
        status: Option<&str>,
        complete: bool,
    ) {
        let mut commands = self.commands.lock().unwrap();
        let known = commands.contains_key(id);
        if !known && command.is_none() {
            return;
        }
        let item = commands
            .entry(id.to_owned())
            .or_insert_with(|| json!({ "id": id, "command": "" }));
        if let Some(command) = command.filter(|command| !command.is_empty()) {
            item["command"] = json!(command);
        }
        if let Some(output) = output {
            item["aggregated_output"] = json!(output);
        }
        if let Some(extra) = append.filter(|extra| !extra.is_empty()) {
            let mut text = item["aggregated_output"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            text.push_str(extra);
            item["aggregated_output"] = json!(text);
        }
        if let Some(code) = exit_code {
            item["exit_code"] = json!(code);
        }
        if let Some(status) = status {
            item["status"] = json!(status);
        }
        let snapshot = item.clone();
        if complete {
            commands.remove(id);
        }
        drop(commands);
        if let Some(run) = self.active_run() {
            let _ = crate::orchestration_work::record_command(
                &self.state,
                &self.thread,
                &run,
                &snapshot,
                complete,
                Some(&self.driver),
            );
        }
    }

    /// Marks commands still running when the turn ends as finished.
    pub(crate) fn finish_open(&self, failed: bool) {
        let open: Vec<String> = self.commands.lock().unwrap().keys().cloned().collect();
        for id in open {
            self.update(
                &id,
                None,
                None,
                None,
                None,
                Some(if failed { "failed" } else { "completed" }),
                true,
            );
        }
    }
}

#[allow(dead_code)]
pub(crate) fn content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(content_text).collect();
            (!parts.is_empty()).then(|| parts.join(""))
        }
        Value::Object(_) => {
            if let Some(text) = value.get("text").and_then(Value::as_str) {
                return Some(text.to_owned());
            }
            for key in ["content", "output", "stdout"] {
                if let Some(text) = value.get(key).and_then(content_text) {
                    return Some(text);
                }
            }
            None
        }
        _ => None,
    }
}

#[allow(dead_code)]
pub(crate) fn shell_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "execute"
            | "run_command"
            | "run_terminal_command"
            | "terminal"
            | "command"
    )
}

pub(crate) async fn run_turn(
    state: &Arc<AppState>,
    thread_id: &str,
    turn: &crate::threads::ProviderTurn,
    controls: &mut tokio::sync::mpsc::Receiver<crate::codex_session::Control>,
) -> Result<String, String> {
    let installation_gate = state.providers.updates.gate(turn.driver);
    let _hold_installation = installation_gate.read().await;
    let cfg = instance_config(state, &turn.instance, turn.driver);
    let cwd_path = Path::new(&turn.cwd);
    std::fs::create_dir_all(cwd_path).map_err(|_| "Could not open the provider workspace.")?;
    let mut projection = Projection::new(state, thread_id, turn)?;
    let recorder = CommandRecorder::new(state, thread_id, turn.driver);
    let result = match turn.driver {
        "fx" => acp_live::run(&mut projection, &cfg.binary("fx"), &["acp"], controls).await,
        "kiro" => {
            acp_live::run(
                &mut projection,
                &cfg.binary("kiro-cli"),
                &["acp", "--agent-engine=v3", "--auth-method=cli"],
                controls,
            )
            .await
        }
        "antigravity" => {
            acp_live::run(
                &mut projection,
                &super::antigravity_install::binary(state, &cfg),
                &["acp"],
                controls,
            )
            .await
        }
        "acpRegistry" => {
            let (bin, args) = super::manage::acp_command(state, &turn.instance).await?;
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            acp_live::run(&mut projection, &bin, &args, controls).await
        }
        driver => {
            let result = match driver {
                "cursor" => super::cursor::run(&cfg, &mut projection, controls).await,
                "pi" => run_pi(&cfg, &mut projection, controls).await,
                "muse" => super::muse::run(&cfg, &mut projection, controls).await,
                "opencode" => super::opencode::run(&cfg, &mut projection, controls).await,
                _ => Err("The selected provider is unavailable.".into()),
            };
            result.map(|(session, answer)| {
                if !session.is_empty() {
                    projection.set_native(&session);
                }
                answer
            })
        }
    };
    recorder.finish_open(result.is_err());
    match &result {
        Ok(_) => projection.settle("completed"),
        Err(message) => {
            projection.failure(message);
            projection.settle("failed");
        }
    }
    result
}

async fn run_pi(
    cfg: &super::InstanceConfig,
    projection: &mut Projection<'_>,
    controls: &mut tokio::sync::mpsc::Receiver<crate::codex_session::Control>,
) -> Result<(String, String), String> {
    let turn = projection.turn;
    let mut cmd = super::process::command_for(&cfg.binary("pi"));
    cmd.args(["--mode", "rpc"])
        .current_dir(&turn.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(native) = &turn.native {
        cmd.args(["--session", native]);
    }
    if let Some(model) = turn
        .model
        .as_deref()
        .filter(|model| !model.eq_ignore_ascii_case("default"))
    {
        if let Some((provider, id)) = model.split_once('/') {
            cmd.args(["--provider", provider, "--model", id]);
        } else {
            cmd.args(["--model", model]);
        }
    }
    if let Some(effort) = turn.effort.as_deref() {
        cmd.args(["--thinking", effort]);
    }
    let servers = crate::mcp_gateway::provider_servers(
        projection.state,
        projection.thread,
        &format!("session:rs3:{}", turn.run),
    );
    let bridge = tempfile::tempdir_in(&projection.state.t3_home)
        .map_err(|_| "Could not stage Pi's tool extension.")?;
    let path = bridge.path().join("pi-t3-mcp-extension.ts");
    std::fs::write(&path, include_bytes!("pi_mcp.ts"))
        .map_err(|_| "Could not write Pi's tool extension.")?;
    cmd.arg("--extension")
        .arg(path)
        .env("RS3_PI_MCP_SERVERS", json!(servers).to_string())
        .env("RS3_PI_RUNTIME_MODE", &turn.runtime_mode);
    let (mut child, _tree) = super::process::spawn_turn(&mut cmd)?;
    let mut stdin = child.stdin.take().ok_or("Pi stdin missing.")?;
    let stdout = child.stdout.take().ok_or("Pi stdout missing.")?;
    let mut lines = BufReader::new(stdout).lines();
    let setup = pi_request(&mut stdin, &mut lines, "get_state").await?;
    if let Some(native) = setup["sessionFile"].as_str() {
        projection.set_native(native);
    }
    let before = pi_request(&mut stdin, &mut lines, "get_entries").await.ok();
    write_line(
        &mut stdin,
        &json!({"id":"t3-prompt","type":"prompt","message":turn.text}).to_string(),
    )
    .await?;
    let mut reply = String::new();
    let mut thought = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    let mut pending = std::collections::HashMap::<String, Value>::new();
    loop {
        let line = tokio::select! {
            line = tokio::time::timeout_at(deadline, lines.next_line()) => {
                line.map_err(|_| "Pi prompt timed out.")?
                    .map_err(|_| "Could not read the Pi stream.")?.ok_or("Pi exited before completing the turn.")?
            }
            Some(control) = controls.recv() => {
                match control {
                    crate::codex_session::Control::Reply { request_id, reply } => {
                        if let Some(frame) = pending.remove(&request_id) {
                            let mut answer = json!({"type":"extension_ui_response","id":frame["id"]});
                            if frame["method"] == "confirm" {
                                answer["confirmed"] = json!(matches!(reply["decision"].as_str(),Some("accept"|"acceptForSession"|"acceptAlways")));
                            } else if matches!(reply["decision"].as_str(),Some("decline"|"cancel")) {
                                answer["cancelled"] = json!(true);
                            } else {
                                answer["value"] = reply["answers"]["answer"].clone();
                            }
                            write_line(&mut stdin,&answer.to_string()).await?;
                        }
                    }
                    crate::codex_session::Control::StopTask { confirmed,.. } => { let _=confirmed.send(false); }
                    crate::codex_session::Control::Steer { message, item_id } => {
                        if let Some(text)=message["text"].as_str() {
                            write_line(&mut stdin,&json!({"type":"steer","message":text,"id":item_id}).to_string()).await?;
                        }
                    }
                }
                continue;
            }
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match value["type"].as_str() {
            Some("message_update") => {
                let event = &value["assistantMessageEvent"];
                if let Some(delta) = event["delta"].as_str() {
                    match event["type"].as_str() {
                        Some("text_delta") => {
                            reply.push_str(delta);
                            projection.assistant(&reply)?;
                        }
                        Some("thinking_delta") => {
                            thought.push_str(delta);
                            projection.item(
                                "thought",
                                "running",
                                json!({"type":"reasoning","text":thought}),
                            )?;
                        }
                        _ => {}
                    }
                }
            }
            Some("tool_execution_start" | "tool_execution_update" | "tool_execution_end") => {
                if let Some(id) = value["toolCallId"].as_str() {
                    let status = match value["type"].as_str() {
                        Some("tool_execution_end") if value["isError"] == true => "failed",
                        Some("tool_execution_end") => "completed",
                        _ => "running",
                    };
                    let key = format!("tool:{id}");
                    let mut data = json!({"title":value["toolName"],"toolName":value["toolName"],"type":"dynamic_tool"});
                    if let Some(args) = value.get("args") {
                        data["input"] = args.clone();
                    }
                    if let Some(output) = value.get("result").or_else(|| value.get("partialResult"))
                    {
                        data["output"] = output.clone();
                    }
                    projection.item(&key, status, data)?;
                }
            }
            Some("extension_ui_request") if value["id"].is_string() => {
                let (kind, data) = match value["method"].as_str() {
                    Some("confirm") => {
                        let title = value["title"].as_str().unwrap_or_default();
                        let kind = if title.contains("bash") {
                            "command"
                        } else if title.contains("write") || title.contains("edit") {
                            "file-change"
                        } else {
                            "permission"
                        };
                        (
                            kind,
                            json!({"message":value["message"],"reason":value["title"],"options":[
                                {"decision":"accept","label":"Allow this call"},
                                {"decision":"decline","label":"Decline"}
                            ]}),
                        )
                    }
                    Some("select" | "input" | "editor") => {
                        let options: Vec<_> = value["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|option| {
                                let label = option.as_str()?;
                                Some(json!({"label":label,"description":label}))
                            })
                            .collect();
                        (
                            "user_input",
                            json!({"questions":[{"id":"answer","header":"Pi",
                            "question":value["title"].as_str().filter(|title|!title.trim().is_empty()).unwrap_or("Answer Pi"),
                            "isOther":options.is_empty(),"options":options}]}),
                        )
                    }
                    _ => continue,
                };
                let request = crate::orchestration_runtime::begin(
                    projection.state,
                    projection.thread,
                    &turn.run,
                    kind,
                    &data,
                    &value["id"],
                )?;
                pending.insert(request, value);
            }
            Some("response") if value["command"] == "steer" => {
                if let Some(item) = value["id"].as_str() {
                    crate::orchestration_runtime::finish_steer(
                        projection.state,
                        projection.thread,
                        item,
                        value["success"] == true,
                    );
                }
            }
            Some("response") if value["id"] == "t3-prompt" && value["success"] == false => {
                return Err(pi_error(&value["error"]));
            }
            Some("agent_end") => {
                let messages = value["messages"].as_array();
                let last = messages.and_then(|messages| {
                    messages.iter().rev().find(|msg| msg["role"] == "assistant")
                });
                if let Some(last) = last.filter(|msg| msg["stopReason"] == "error") {
                    return Err(pi_error(&last["errorMessage"]));
                }
                if reply.is_empty() {
                    if let Some(parts) = last.and_then(|msg| msg["content"].as_array()) {
                        reply = parts
                            .iter()
                            .filter(|part| part["type"] == "text")
                            .filter_map(|part| part["text"].as_str())
                            .collect();
                    }
                }
                break;
            }
            _ => {}
        }
    }
    if let Some(before) = before {
        let mut request = json!({"type":"get_entries"});
        if let Some(leaf) = before["leafId"].as_str() {
            request["since"] = json!(leaf);
        }
        if let Ok(after) = pi_rpc(&mut stdin, &mut lines, request).await {
            if let Some(entry) = pi_prompt_entry(&after, before["leafId"].as_str()) {
                projection.set_native_turn(entry)?;
            }
        }
    }
    let session = pi_request(&mut stdin, &mut lines, "get_state")
        .await
        .ok()
        .and_then(|state| state["sessionFile"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let _ = child.kill().await;
    drop(bridge);
    Ok((session, reply))
}

fn pi_error(value: &Value) -> String {
    let message = value.as_str().unwrap_or("").to_ascii_lowercase();
    if ["quota", "rate limit", "usage limit", "429"]
        .iter()
        .any(|marker| message.contains(marker))
    {
        "Pi usage limit reached.".into()
    } else {
        "Pi turn failed.".into()
    }
}

async fn pi_request(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    method: &str,
) -> Result<Value, String> {
    pi_rpc(stdin, lines, json!({"type":method})).await
}

async fn pi_rpc(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    mut request: Value,
) -> Result<Value, String> {
    let id = uuid::Uuid::new_v4().to_string();
    request["id"] = json!(id);
    write_line(stdin, &request.to_string()).await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|_| "Could not read Pi state.")?
        {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value["id"] == id && value["type"] == "response" {
                return if value["success"] == true {
                    Ok(value["data"].clone())
                } else {
                    Err(pi_error(&value["error"]))
                };
            }
        }
        Err("Pi closed before returning session state.".into())
    })
    .await
    .map_err(|_| "Pi did not return session state.".to_owned())?
}

fn pi_prompt_entry<'a>(listing: &'a Value, leaf_before: Option<&str>) -> Option<&'a str> {
    let entries: std::collections::HashMap<&str, &Value> = listing["entries"]
        .as_array()?
        .iter()
        .filter_map(|entry| Some((entry["id"].as_str()?, entry)))
        .collect();
    let mut at = listing["leafId"].as_str();
    let mut user = None;
    for _ in 0..=entries.len() {
        let Some(id) = at else {
            return leaf_before.is_none().then_some(user).flatten();
        };
        if Some(id) == leaf_before {
            return user;
        }
        let entry = entries.get(id)?;
        if entry["message"]["role"] == "user" {
            user = Some(id);
        }
        at = entry["parentId"].as_str();
    }
    None
}

pub(crate) async fn rewind_pi(
    bin: &str,
    cwd: &str,
    session: &str,
    entry: &str,
) -> Result<String, String> {
    let mut command = super::process::command_for(bin);
    command
        .args(["--mode", "rpc", "--session", session])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, _tree) = super::process::spawn_turn(&mut command)?;
    let mut stdin = child.stdin.take().ok_or("Pi stdin unavailable.")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("Pi stdout unavailable.")?).lines();
    let opened = pi_request(&mut stdin, &mut lines, "get_state").await?;
    if opened["sessionFile"] != session {
        return Err("Pi opened a different session file.".into());
    }
    let entries = pi_request(&mut stdin, &mut lines, "get_entries").await?;
    if !entries["entries"].as_array().is_some_and(|entries| {
        entries
            .iter()
            .any(|candidate| candidate["id"] == entry && candidate["message"]["role"] == "user")
    }) {
        return Err("The Pi checkpoint no longer identifies a user message.".into());
    }
    let fork = pi_rpc(
        &mut stdin,
        &mut lines,
        json!({"type":"fork","entryId":entry}),
    )
    .await?;
    if fork["cancelled"] == true {
        return Err("A Pi extension cancelled the session fork.".into());
    }
    let state = pi_request(&mut stdin, &mut lines, "get_state").await?;
    let file = state["sessionFile"]
        .as_str()
        .filter(|file| !file.is_empty() && *file != session)
        .ok_or("Pi did not persist the forked session.")?
        .to_owned();
    let _ = child.kill().await;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_forks_before_the_recorded_turn_prompt() {
        let tape=include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/thread_rollback/pi_transcript.ndjson");
        let mut head = None;
        let mut found = false;
        for data in tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["label"] == "response:get_entries")
            .map(|row| row["frame"]["data"].clone())
        {
            if let Some(prompt) = pi_prompt_entry(&data, head.as_deref()) {
                assert!(data["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["id"] == prompt && entry["message"]["role"] == "user"));
                found = true;
            }
            head = data["leafId"].as_str().map(str::to_owned);
        }
        assert!(found);
    }
}

/// Records Pi bash executions (tool_execution_start/update/end) as command items.
fn record_pi_tool(recorder: &CommandRecorder, value: &Value) {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        kind,
        "tool_execution_start" | "tool_execution_update" | "tool_execution_end"
    ) {
        return;
    }
    let Some(id) = value.get("toolCallId").and_then(Value::as_str) else {
        return;
    };
    let name = value.get("toolName").and_then(Value::as_str).unwrap_or("");
    let command = value.pointer("/args/command").and_then(Value::as_str);
    let command = if kind == "tool_execution_start" && shell_tool(name) {
        Some(command.unwrap_or(""))
    } else {
        command.filter(|_| shell_tool(name))
    };
    let output = if kind == "tool_execution_update" {
        value.get("partialResult").and_then(content_text)
    } else if kind == "tool_execution_end" {
        value.get("result").and_then(content_text)
    } else {
        None
    };
    let complete = kind == "tool_execution_end";
    let status = complete.then(|| {
        if value.get("isError").and_then(Value::as_bool) == Some(true) {
            "failed"
        } else {
            "completed"
        }
    });
    recorder.update(id, command, output.as_deref(), None, None, status, complete);
}

/// Records Muse bash tool calls (item/started, item/updated, item/completed) as command items.
fn record_muse_tool(recorder: &CommandRecorder, value: &Value) {
    let method = value.get("method").and_then(Value::as_str).unwrap_or("");
    if !matches!(method, "item/started" | "item/updated" | "item/completed") {
        return;
    }
    let item = &value["params"]["item"];
    if item.get("kind").and_then(Value::as_str) != Some("toolCall") {
        return;
    }
    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
    if !shell_tool(tool) {
        return;
    }
    let Some(id) = item
        .get("callId")
        .or_else(|| item.get("itemId"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let args = item.get("args");
    let parsed_args = args
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let command = parsed_args
        .as_ref()
        .or(args)
        .and_then(|args| args.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let output = item
        .get("visibleOutput")
        .and_then(content_text)
        .or_else(|| item.get("output").and_then(content_text));
    let status = item.get("status").and_then(Value::as_str);
    let complete = method == "item/completed"
        || matches!(status, Some("completed" | "failed" | "cancelled" | "error"));
    let status = if complete {
        Some(
            if matches!(status, Some("failed" | "error" | "cancelled")) {
                "failed"
            } else {
                "completed"
            },
        )
    } else {
        None
    };
    recorder.update(
        id,
        Some(command),
        output.as_deref(),
        None,
        None,
        status,
        complete,
    );
}

#[allow(dead_code)]
async fn get_json_local(url: &str) -> Result<Value, String> {
    let (status, text) = super::process::http_get(url, None, 30_000).await?;
    if !(200..300).contains(&status) {
        return Err(format!("OpenCode {url} returned HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// Records OpenCode bash/shell tool parts found in a prompt reply or message list.
#[allow(dead_code)]
fn record_opencode_tools(recorder: &CommandRecorder, value: &Value) {
    fn walk(recorder: &CommandRecorder, value: &Value) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(recorder, item);
                }
            }
            Value::Object(_) => {
                if value.get("type").and_then(Value::as_str) == Some("tool") {
                    let tool = value.get("tool").and_then(Value::as_str).unwrap_or("");
                    let lowered = tool.to_ascii_lowercase();
                    if lowered.contains("bash") || lowered.contains("shell") {
                        let id = value
                            .get("callID")
                            .or_else(|| value.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !id.is_empty() {
                            let state = &value["state"];
                            let command = state
                                .pointer("/input/command")
                                .and_then(Value::as_str)
                                .or_else(|| value.pointer("/input/command").and_then(Value::as_str))
                                .unwrap_or("");
                            let output = state
                                .get("output")
                                .and_then(content_text)
                                .or_else(|| state.get("error").and_then(content_text));
                            let status = state.get("status").and_then(Value::as_str);
                            let complete = matches!(status, Some("completed" | "error" | "failed"));
                            let exit = state.pointer("/metadata/exit").and_then(Value::as_i64);
                            recorder.update(
                                id,
                                Some(command),
                                output.as_deref(),
                                None,
                                exit,
                                complete.then_some(if matches!(status, Some("error" | "failed")) {
                                    "failed"
                                } else {
                                    "completed"
                                }),
                                complete,
                            );
                        }
                    }
                    return;
                }
                for key in ["parts", "data", "info", "messages"] {
                    if let Some(child) = value.get(key) {
                        walk(recorder, child);
                    }
                }
            }
            _ => {}
        }
    }
    walk(recorder, value);
}

/// Runs cursor-agent with stream-json output, recording shell tool calls as they stream.
/// Returns the exit code and the assistant reply text.
#[allow(dead_code)]
async fn run_cursor_stream(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    recorder: &CommandRecorder,
) -> Result<super::process::CmdOut, String> {
    use tokio::process::Command;
    let mut command = if cfg!(windows) {
        let lower = bin.to_ascii_lowercase();
        if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let mut command = Command::new("cmd.exe");
            command.args(["/D", "/C", bin]);
            command
        } else {
            Command::new(bin)
        }
    } else {
        Command::new(bin)
    };
    let mut child = command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().ok_or("cursor-agent stdout missing")?;
    let mut stderr = child.stderr.take().ok_or("cursor-agent stderr missing")?;
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text).await;
        text
    });
    let mut lines = BufReader::new(stdout).lines();
    let mut reply = String::new();
    let mut raw = String::new();
    let mut parsed_any = false;
    let mut result_text: Option<String> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| "cursor-agent timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let Some(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            raw.push_str(&line);
            raw.push('\n');
            continue;
        };
        parsed_any = true;
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(parts) = value.pointer("/message/content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            reply.push_str(text);
                        }
                    }
                }
            }
            Some("tool_call") => record_cursor_tool_call(recorder, &value),
            Some("result") => {
                result_text = value
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            _ => {}
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let stderr = stderr_task.await.unwrap_or_default();
    if !parsed_any {
        // Not stream-json output (unsupported flag or plain failure).
        if raw.trim().is_empty() && !status.success() {
            return Err(stderr);
        }
        return Ok(super::process::CmdOut {
            code: status.code().unwrap_or(-1),
            stdout: raw,
            stderr,
        });
    }
    let stdout = if reply.trim().is_empty() {
        result_text.unwrap_or(reply)
    } else {
        reply
    };
    Ok(super::process::CmdOut {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr,
    })
}

fn cursor_shell_call(value: &Value) -> Option<&Value> {
    let call = value.get("tool_call")?;
    call.get("shellToolCall")
        .or_else(|| call.get("shell"))
        .or_else(|| (call.get("type").and_then(Value::as_str) == Some("shell")).then_some(call))
}

fn record_cursor_tool_call(recorder: &CommandRecorder, value: &Value) {
    let Some(shell) = cursor_shell_call(value) else {
        return;
    };
    let Some(id) = value
        .get("call_id")
        .or_else(|| value.get("callId"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let command = shell
        .pointer("/args/command")
        .and_then(Value::as_str)
        .unwrap_or("");
    let result = shell.get("result");
    let body = result.and_then(|result| result.get("success").or_else(|| result.get("failure")));
    let output = body.and_then(|body| {
        if let Some(text) = body
            .get("interleavedOutput")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
        let stdout = body.get("stdout").and_then(Value::as_str).unwrap_or("");
        let stderr = body.get("stderr").and_then(Value::as_str).unwrap_or("");
        let mut text = stdout.to_owned();
        text.push_str(stderr);
        (!text.is_empty()).then_some(text)
    });
    let exit = body
        .and_then(|body| body.get("exitCode").or_else(|| body.get("code")))
        .and_then(Value::as_i64);
    let complete = value.get("subtype").and_then(Value::as_str) == Some("completed");
    let failed = result.is_some_and(|result| {
        result.get("failure").is_some()
            || result.get("rejected").is_some()
            || result.get("spawnError").is_some()
            || result.get("timeout").is_some()
    });
    recorder.update(
        id,
        Some(command),
        output.as_deref(),
        None,
        exit,
        complete.then_some(if failed { "failed" } else { "completed" }),
        complete,
    );
}

/// Records shell tool calls listed in a Cursor cloud conversation, when present.
fn record_cursor_conversation_tools(recorder: &CommandRecorder, body: &str) {
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let Some(messages) = parsed.get("messages").and_then(Value::as_array) else {
        return;
    };
    for (index, message) in messages.iter().enumerate() {
        let kind = message
            .get("type")
            .or_else(|| message.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind != "tool_call" && kind != "tool" {
            continue;
        }
        let name = message
            .get("name")
            .or_else(|| message.get("tool"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let lowered = name.to_ascii_lowercase();
        if !shell_tool(name) && !lowered.contains("shell") && !lowered.contains("bash") {
            continue;
        }
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("cursor-cloud-{index}"));
        let command = message
            .pointer("/args/command")
            .or_else(|| message.pointer("/input/command"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let output = message
            .get("output")
            .or_else(|| message.get("result"))
            .and_then(content_text);
        recorder.update(
            &id,
            Some(command),
            output.as_deref(),
            None,
            None,
            Some("completed"),
            true,
        );
    }
}
