use crate::codex_session::Control;
use crate::orchestration::{list, required};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread, ProviderTurn, TurnProcessTree};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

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
    command.arg(
        match (turn.runtime_mode.as_str(), turn.interaction_mode.as_str()) {
            ("read-only", _) | (_, "plan") => "plan",
            ("full-access", _) => "bypassPermissions",
            _ => "default",
        },
    );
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
    let mut session = turn.native.clone();
    send(
        &mut output,
        user_message(&turn.text, session.as_deref(), &turn.message),
    )
    .await?;
    let result = async {
        let mut pending = HashMap::<String,(String,Value)>::new();
        let mut stops = HashMap::<String,oneshot::Sender<bool>>::new();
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
                                    crate::orchestration_work::record_command(state,thread,&turn.run,&item,false)?;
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
                                crate::orchestration_work::record_command(state,thread,&turn.run,&item,true)?;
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
        prompt,
    ]);
    command
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = tokio::time::timeout(std::time::Duration::from_secs(45), command.output())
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
}
