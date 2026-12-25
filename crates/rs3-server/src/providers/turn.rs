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
