use crate::orchestration::{list, required};
use crate::state::AppState;
use crate::threads::{ProviderTurn, TurnProcessTree};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::sync::{mpsc, oneshot};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum Control {
    StopTask {
        task_id: String,
        confirmed: oneshot::Sender<bool>,
    },
    Steer {
        message: Value,
        item_id: String,
    },
    Reply {
        request_id: String,
        reply: Value,
    },
}

struct Channel<R, W> {
    input: W,
    output: Lines<R>,
    next_id: u64,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Channel<R, W> {
    fn new(input: W, output: R) -> Self {
        Self {
            input,
            output: output.lines(),
            next_id: 0,
        }
    }

    async fn send(&mut self, value: &Value) -> Result<(), String> {
        let mut line = value.to_string();
        line.push('\n');
        self.input
            .write_all(line.as_bytes())
            .await
            .map_err(|_| "Codex protocol input closed".to_owned())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        self.send(&json!({"id":self.next_id,"method":method,"params":params}))
            .await?;
        Ok(self.next_id)
    }

    async fn frame(&mut self) -> Result<Value, String> {
        loop {
            let line = self
                .output
                .next_line()
                .await
                .map_err(|_| "Could not read the Codex protocol")?
                .ok_or("Codex session closed")?;
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                return Ok(value);
            }
        }
    }

    async fn handshake(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.request(method, params).await?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            loop {
                let frame = self.frame().await?;
                if frame["id"] == id && frame["method"].is_null() {
                    if !frame["error"].is_null() { return Err(format!("Codex rejected {method}")); }
                    return Ok(frame["result"].clone());
                }
                if let Some(request) = frame.get("id").filter(|_| frame["method"].is_string()) {
                    self.send(&json!({"id":request,"error":{"code":-32601,"message":"Request unavailable during session setup"}})).await?;
                }
            }
        }).await.map_err(|_| format!("Codex did not answer {method}"))?
    }
}

pub(crate) fn input(message: &Value, text: &str) -> Vec<Value> {
    let body = format!(
        "{text}{}",
        crate::orchestration_attachments::file_paths(message)
    );
    let mut parts = vec![json!({"type":"text","text":body,"text_elements":[]})];
    for file in list(message, "attachments") {
        if let Some(path) = file["rs3LocalPath"]
            .as_str()
            .filter(|_| file["type"] == "image")
        {
            parts.push(json!({"type":"localImage","path":path}));
        }
    }
    parts
}

fn runtime_settings(turn: &ProviderTurn) -> Value {
    let (sandbox, approval) = match turn.runtime_mode.as_str() {
        "full-access" => ("danger-full-access", "never"),
        "read-only" => ("read-only", "on-request"),
        _ => ("workspace-write", "on-request"),
    };
    let mut settings = json!({"cwd":turn.cwd,"sandbox":sandbox,"approvalPolicy":approval});
    if let Some(model) = &turn.model {
        settings["model"] = json!(model);
    }
    if let Some(effort) = turn.effort.as_deref().filter(|effort| {
        matches!(
            *effort,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
        )
    }) {
        settings["config"] = json!({"model_reasoning_effort":effort});
    }
    if !turn.disabled_skills.is_empty() {
        let config: Vec<_> = turn
            .disabled_skills
            .iter()
            .map(|name| json!({"name":name,"enabled":false}))
            .collect();
        if settings["config"].is_null() {
            settings["config"] = json!({});
        }
        settings["config"]["skills"] = json!({"config":config});
    }
    settings
}

pub(crate) async fn run(
    state: &AppState,
    thread_id: &str,
    turn: ProviderTurn,
    mut cancelled: oneshot::Receiver<()>,
    mut controls: mpsc::Receiver<Control>,
) -> Option<Result<String, String>> {
    match execute(state, thread_id, turn, &mut cancelled, &mut controls).await {
        Ok(outcome) => outcome.map(Ok),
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
    let (mut child, tree, mut channel) = spawn(&turn.cwd)?;
    let prepared = tokio::select! {
        biased;
        _ = &mut *cancelled => None,
        result = prepare(&mut channel,&turn) => Some(result),
    };
    let result = if let Some(result) = prepared {
        let (native, turn_id) = result?;
        state
            .db
            .set_native_thread_id(thread, &turn.run, &native, &turn.cwd);
        crate::orchestration_runtime::session_started(state, thread, &turn)?;
        drive(
            &mut channel,
            state,
            thread,
            &turn.run,
            &native,
            &turn_id,
            cancelled,
            controls,
        )
        .await
    } else {
        Ok(None)
    };
    drop(channel);
    drop(tree);
    let _ = child.kill().await;
    crate::orchestration_runtime::session_ended(state, thread, &turn.run);
    result
}

type ProcessChannel = Channel<BufReader<tokio::process::ChildStdout>, tokio::process::ChildStdin>;

fn spawn(cwd: &str) -> Result<(tokio::process::Child, TurnProcessTree, ProcessChannel), String> {
    let mut cmd = tokio::process::Command::new("codex");
    cmd.args(["app-server", "--listen", "stdio://"])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|_| "Cannot start Codex app-server")?;
    let tree = TurnProcessTree::attach(&child).map_err(|error| error.to_string())?;
    let channel = Channel::new(
        child.stdin.take().ok_or("Codex stdin is unavailable")?,
        BufReader::new(child.stdout.take().ok_or("Codex stdout is unavailable")?),
    );
    Ok((child, tree, channel))
}

async fn initialize<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    channel: &mut Channel<R, W>,
) -> Result<(), String> {
    channel.handshake("initialize",json!({
        "clientInfo":{"name":"t3code","title":"T3 Code","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true},
    })).await?;
    channel.send(&json!({"method":"initialized"})).await
}

pub(crate) async fn fork(
    cwd: &str,
    native: &str,
    boundary: Option<&str>,
) -> Result<String, String> {
    let (mut child, tree, mut channel) = spawn(cwd)?;
    let result = async {
        initialize(&mut channel).await?;
        let mut params = json!({"threadId":native,"excludeTurns":true});
        if let Some(boundary) = boundary {
            params["lastTurnId"] = json!(boundary);
        }
        let reply = channel.handshake("thread/fork", params).await?;
        Ok::<_, String>(required(&reply["thread"], "id")?.to_owned())
    }
    .await;
    drop(channel);
    drop(tree);
    let _ = child.kill().await;
    result
}

pub(crate) async fn title(cwd: &str, model: &str, prompt: &str) -> Result<String, String> {
    let (mut child, tree, mut channel) = spawn(cwd)?;
    let result = tokio::time::timeout(HANDSHAKE_TIMEOUT,async {
        initialize(&mut channel).await?;
        let opened = channel.handshake("thread/start",json!({
            "cwd":cwd,"model":model,"ephemeral":true,"sandbox":"read-only","approvalPolicy":"never",
        })).await?;
        let thread = required(&opened["thread"],"id")?;
        let start = channel.request("turn/start",json!({"threadId":thread,"input":input(&Value::Null,prompt)})).await?;
        let mut text = String::new();
        loop {
            let frame = channel.frame().await?;
            match frame["method"].as_str() {
                Some("item/completed") if frame["params"]["threadId"] == thread && frame["params"]["item"]["type"] == "agentMessage" => {
                    if let Some(chunk) = frame["params"]["item"]["text"].as_str() { text.push_str(chunk); }
                }
                Some("turn/completed") if frame["params"]["threadId"] == thread => {
                    if frame["params"]["turn"]["status"] != "completed" { return Err("Title generation failed".into()); }
                    return Ok(text);
                }
                Some(_) if frame.get("id").is_some() => {
                    let id = &frame["id"];
                    channel.send(&json!({"id":id,"error":{"code":-32601,"message":"Title generation does not use external tools"}})).await?;
                }
                None if frame["id"] == start && !frame["error"].is_null() => return Err("Title generation failed".into()),
                _ => {}
            }
        }
    }).await;
    drop(channel);
    drop(tree);
    let _ = child.kill().await;
    result.map_err(|_| "Title generation timed out".to_owned())?
}

const INVESTIGATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Runs a read-only investigation turn in `cwd` using Codex app-server and returns the reply text.
pub(crate) async fn investigate(cwd: &str, model: &str, prompt: &str) -> Result<String, String> {
    let (mut child, tree, mut channel) = spawn(cwd)?;
    let result = tokio::time::timeout(INVESTIGATION_TIMEOUT, async {
        initialize(&mut channel).await?;
        let opened = channel
            .handshake(
                "thread/start",
                json!({
                    "cwd": cwd,
                    "model": model,
                    "ephemeral": true,
                    "sandbox": "read-only",
                    "approvalPolicy": "never",
                }),
            )
            .await?;
        let thread = required(&opened["thread"], "id")?;
        let start = channel
            .request(
                "turn/start",
                json!({"threadId": thread, "input": input(&Value::Null, prompt)}),
            )
            .await?;
        let mut text = String::new();
        loop {
            let frame = channel.frame().await?;
            match frame["method"].as_str() {
                Some("item/completed")
                    if frame["params"]["threadId"] == thread
                        && frame["params"]["item"]["type"] == "agentMessage" =>
                {
                    if let Some(chunk) = frame["params"]["item"]["text"].as_str() {
                        text.push_str(chunk);
                    }
                }
                Some("turn/completed") if frame["params"]["threadId"] == thread => {
                    if frame["params"]["turn"]["status"] != "completed" {
                        return Err("Codex review guide generation failed.".into());
                    }
                    return Ok(text);
                }
                Some(_) if frame.get("id").is_some() => {
                    let id = &frame["id"];
                    channel
                        .send(&json!({
                            "id": id,
                            "error": {"code": -32601, "message": "Review guide investigation is read-only"}
                        }))
                        .await?;
                }
                None if frame["id"] == start && !frame["error"].is_null() => {
                    return Err("Codex review guide generation failed.".into());
                }
                _ => {}
            }
        }
    })
    .await;
    drop(channel);
    drop(tree);
    let _ = child.kill().await;
    result.map_err(|_| "Review guide investigation timed out.".to_owned())?
}

pub(crate) async fn rewind(
    cwd: &str,
    native: &str,
    kept: Option<&str>,
    removed: &[String],
) -> Result<(), String> {
    if removed.is_empty() {
        return Ok(());
    }
    let (mut child, tree, mut channel) = spawn(cwd)?;
    let result = async {
        initialize(&mut channel).await?;
        channel.handshake("thread/resume",json!({"threadId":native,"excludeTurns":true})).await?;
        let gone: std::collections::HashSet<_> = removed.iter().map(String::as_str).collect();
        let mut seen = std::collections::HashSet::<String>::new();
        let mut cursor = Value::Null;
        let mut anchor = None;
        let mut found = kept.is_none();
        loop {
            let page = channel.handshake("thread/turns/list",json!({
                "threadId":native,"cursor":cursor,"limit":100,"sortDirection":"desc","itemsView":"summary",
            })).await?;
            for turn in list(&page,"data") {
                if let Some(id) = turn["id"].as_str() {
                    if Some(id) == kept { found = true; break; }
                    if gone.contains(id) { anchor = Some(id.to_owned()); }
                }
            }
            if kept.is_some() && found { break; }
            cursor = page["nextCursor"].clone();
            let Some(token) = cursor.as_str() else { break; };
            if !seen.insert(token.to_owned()) || seen.len() > 100 { return Err("Codex pagination did not reach the checkpoint boundary".into()); }
        }
        if !found { return Err("The checkpoint's native turn is unavailable".into()); }
        if let Some(anchor) = anchor {
            channel.handshake("thread/revert",json!({"threadId":native,"beforeTurnId":anchor})).await?;
        }
        Ok(())
    }.await;
    drop(channel);
    drop(tree);
    let _ = child.kill().await;
    result
}

async fn prepare<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    channel: &mut Channel<R, W>,
    turn: &ProviderTurn,
) -> Result<(String, String), String> {
    initialize(channel).await?;
    let mut settings = runtime_settings(turn);
    let method = if let Some(native) = &turn.native {
        settings["threadId"] = json!(native);
        "thread/resume"
    } else {
        "thread/start"
    };
    let answer = channel.handshake(method, settings).await?;
    let native = required(&answer["thread"], "id")?.to_owned();
    let mut start = json!({"threadId":native,"input":input(&turn.message,&turn.text)});
    if let Some(effort) = &turn.effort {
        start["effort"] = json!(effort);
    }
    if let Some(schema) = turn.message.get("outputSchema") {
        start["outputSchema"] = schema.clone();
    }
    let id = channel.request("turn/start", start).await?;
    Ok((native, id.to_string()))
}

async fn drive<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    channel: &mut Channel<R, W>,
    state: &AppState,
    thread: &str,
    run: &str,
    native: &str,
    start_request: &str,
    cancelled: &mut oneshot::Receiver<()>,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<Option<String>, String> {
    let mut native_turn: Option<String> = None;
    let mut recorded_turn = false;
    let mut commands = HashMap::<String, Value>::new();
    let mut pending = HashMap::<String, (Value, String, Value)>::new();
    let mut steers = HashMap::<u64, String>::new();
    let mut mcp_requests = HashMap::<
        u64,
        (
            &'static str,
            String,
            tokio::sync::oneshot::Sender<Result<Value, String>>,
        ),
    >::new();
    let (_mcp_guard, mut mcp_rx) = crate::mcp_gateway::register_live_mcp_bridge(vec![
        thread.to_owned(),
        native.to_owned(),
    ]);
    let mut queued_steers = Vec::new();
    let mut reply = String::new();
    let start_deadline = tokio::time::sleep(HANDSHAKE_TIMEOUT);
    tokio::pin!(start_deadline);
    loop {
        tokio::select! {
            biased;
            _ = &mut *cancelled => {
                if let Some(turn) = &native_turn {
                    let _ = tokio::time::timeout(Duration::from_secs(1), async {
                        channel.request("turn/interrupt",json!({"threadId":native,"turnId":turn})).await?;
                        loop {
                            let frame = channel.frame().await?;
                            if frame["method"] == "turn/completed" && frame["params"]["turn"]["id"] == *turn { break; }
                        }
                        Ok::<_,String>(())
                    }).await;
                }
                return Ok(None);
            }
            _ = &mut start_deadline, if native_turn.is_none() => return Err("Codex did not start the turn".into()),
            Some(mcp_req) = mcp_rx.recv() => match mcp_req {
                crate::mcp_gateway::McpBridgeRequest::ListTools { server, reply: reply_tx } => {
                    match channel.request("mcpServerStatus/list", json!({
                        "threadId": native,
                        "serverName": server,
                        "detail": "toolsAndAuthOnly",
                    })).await {
                        Ok(id) => {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            mcp_requests.insert(id, ("listTools", server, tx));
                            tokio::spawn(async move {
                                let mapped = rx.await.map_err(|_| "Codex session closed".to_owned()).and_then(|r| r).map(|val| {
                                    val.as_array().cloned().unwrap_or_default()
                                });
                                let _ = reply_tx.send(mapped);
                            });
                        }
                        Err(e) => { let _ = reply_tx.send(Err(e)); }
                    }
                }
                crate::mcp_gateway::McpBridgeRequest::CallTool { server, tool, arguments, reply: reply_tx } => {
                    match channel.request("mcpServer/tool/call", json!({
                        "threadId": native,
                        "server": server,
                        "tool": tool,
                        "arguments": arguments,
                    })).await {
                        Ok(id) => { mcp_requests.insert(id, ("callTool", server, reply_tx)); }
                        Err(e) => { let _ = reply_tx.send(Err(e)); }
                    }
                }
                crate::mcp_gateway::McpBridgeRequest::ReadResource { server, uri, reply: reply_tx } => {
                    match channel.request("mcpServer/resource/read", json!({
                        "threadId": native,
                        "server": server,
                        "uri": uri,
                    })).await {
                        Ok(id) => { mcp_requests.insert(id, ("readResource", server, reply_tx)); }
                        Err(e) => { let _ = reply_tx.send(Err(e)); }
                    }
                }
            },
            Some(control) = controls.recv() => match control {
                Control::StopTask { confirmed, .. } => { let _ = confirmed.send(false); }
                Control::Reply { request_id, reply } => {
                    if let Some((id, kind, requested)) = pending.remove(&request_id) {
                        channel.send(&provider_reply(&id,&kind,&requested,&reply)).await?;
                    }
                }
                Control::Steer { message, item_id } => {
                    if let Some(turn) = &native_turn {
                        let id = steer(channel,native,turn,&message).await?;
                        steers.insert(id,item_id);
                    } else { queued_steers.push((message,item_id)); }
                }
            },
            frame = channel.frame() => {
                let frame = frame?;
                let data = &frame["params"];
                match frame["method"].as_str() {
                    None => {
                        let id = frame["id"].as_u64().unwrap_or_default();
                        if id.to_string() == start_request {
                            if !frame["error"].is_null() { return Err("Codex rejected turn/start".into()); }
                            if native_turn.is_none() { native_turn = frame["result"]["turn"]["id"].as_str().map(str::to_owned); }
                        } else if let Some(item) = steers.remove(&id) {
                            crate::orchestration_runtime::finish_steer(state,thread,&item,frame["error"].is_null());
                        } else if let Some((kind, server, reply_tx)) = mcp_requests.remove(&id) {
                            if !frame["error"].is_null() {
                                let msg = frame["error"]["message"].as_str().unwrap_or("Codex MCP request failed");
                                let _ = reply_tx.send(Err(msg.to_owned()));
                            } else {
                                let res = &frame["result"];
                                let value = match kind {
                                    "listTools" => {
                                        let tools = res["data"]
                                            .as_array()
                                            .and_then(|arr| arr.iter().find(|entry| entry["name"] == server))
                                            .and_then(|entry| entry["tools"].as_object())
                                            .map(|obj| obj.values().cloned().collect::<Vec<_>>())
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
                    Some("turn/started") if data["threadId"] == native => {
                        native_turn = data["turn"]["id"].as_str().map(str::to_owned);
                    }
                    Some("turn/completed") if data["threadId"] == native => {
                        let status = data["turn"]["status"].as_str();
                        return match status {
                            Some("completed") => Ok(Some(reply)),
                            Some("interrupted") => Ok(None),
                            _ => Err("Codex reported a turn failure".into()),
                        };
                    }
                    Some("item/started" | "item/completed") if data["threadId"] == native => {
                        let item = &data["item"];
                        let complete = frame["method"] == "item/completed";
                        if item["type"] == "agentMessage" && complete {
                            if let Some(text) = item["text"].as_str() {
                                if !reply.is_empty() { reply.push_str("\n\n"); }
                                reply.push_str(text);
                            }
                        } else if item["type"] == "commandExecution" {
                            let key = required(item,"id")?;
                            let mut command = json!({
                                "id":key,"command":item["command"],"aggregated_output":item["aggregatedOutput"],
                                "exit_code":item["exitCode"],"status":item["status"],
                            });
                            if command["aggregated_output"].is_null() {
                                if let Some(old) = commands.get(key) { command["aggregated_output"] = old["aggregated_output"].clone(); }
                            }
                            if complete { commands.remove(key); } else { commands.insert(key.to_owned(),command.clone()); }
                            let _ = crate::orchestration_work::record_command(state,thread,run,&command,complete);
                        }
                    }
                    Some("item/commandExecution/outputDelta") if data["threadId"] == native => {
                        let id = required(data,"itemId")?;
                        if let Some(command) = commands.get_mut(id) {
                            let mut output = command["aggregated_output"].as_str().unwrap_or_default().to_owned();
                            output.push_str(data["delta"].as_str().unwrap_or_default());
                            crate::orchestration_work::keep_command_tail(&mut output);
                            command["aggregated_output"] = json!(output);
                            let _ = crate::orchestration_work::record_command(state,thread,run,command,false);
                        }
                    }
                    Some(method) if frame.get("id").is_some() => {
                        let id = &frame["id"];
                        let kind = match method {
                            "item/commandExecution/requestApproval" => Some("command"),
                            "item/fileChange/requestApproval" => Some("file-change"),
                            "item/permissions/requestApproval" => Some("permission"),
                            "item/tool/requestUserInput" => Some("user_input"),
                            "mcpServer/elicitation/request" => Some("mcp-elicitation"),
                            _ => None,
                        };
                        if let Some(kind) = kind.filter(|_| data["threadId"] == native) {
                            match crate::orchestration_runtime::begin(state,thread,run,kind,data,id) {
                                Ok(request) => { pending.insert(request,(id.clone(),kind.to_owned(),data["permissions"].clone())); }
                                Err(_) => {
                                    channel.send(&provider_reply(id,kind,&data["permissions"],&json!({"decision":"cancel"}))).await?;
                                }
                            }
                        } else {
                            channel.send(&json!({"id":id,"error":{"code":-32601,"message":"Unsupported Codex server request"}})).await?;
                        }
                    }
                    _ => {}
                }
                if let Some(turn) = &native_turn {
                    if !recorded_turn {
                        let connection = state.db.conn.lock().unwrap();
                        let _ = connection.execute(
                            "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.rs3NativeTurnId',?2,'$.rs3NativeThreadId',?3)
                                WHERE run_id=?1 AND thread_id=?4",rusqlite::params![run,turn,native,thread],
                        );
                        recorded_turn = true;
                    }
                    for (message,item) in queued_steers.drain(..) {
                        let id = steer(channel,native,turn,&message).await?;
                        steers.insert(id,item);
                    }
                }
            }
        }
    }
}

async fn steer<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    channel: &mut Channel<R, W>,
    thread: &str,
    turn: &str,
    message: &Value,
) -> Result<u64, String> {
    channel
        .request(
            "turn/steer",
            json!({
                "threadId":thread,"expectedTurnId":turn,"clientUserMessageId":message["id"],
                "input":input(message,message["text"].as_str().unwrap_or_default()),
            }),
        )
        .await
}

fn provider_reply(id: &Value, kind: &str, requested: &Value, reply: &Value) -> Value {
    let decision = reply["decision"].as_str().unwrap_or("cancel");
    let result = match kind {
        "user_input" => {
            let answers: serde_json::Map<String, Value> = reply["answers"]
                .as_object()
                .into_iter()
                .flat_map(|answers| answers.iter())
                .map(|(key, value)| {
                    let values = if value.is_array() {
                        value.clone()
                    } else {
                        json!([value])
                    };
                    (key.clone(), json!({"answers":values}))
                })
                .collect();
            json!({"answers":answers})
        }
        "permission" => {
            let granted = matches!(decision, "accept" | "acceptForSession" | "acceptAlways");
            json!({"permissions":if granted {requested.clone()} else {json!({})},
                "scope":if matches!(decision,"acceptForSession"|"acceptAlways") {"session"} else {"turn"}})
        }
        "mcp-elicitation" => {
            json!({"action":match decision {"accept"|"acceptForSession"|"acceptAlways" => "accept", "decline" => "decline", _ => "cancel"},
            "content":reply.get("answers").cloned().unwrap_or(Value::Null)})
        }
        _ => json!({"decision":if decision == "acceptAlways" {"acceptForSession"} else {decision}}),
    };
    json!({"id":id,"result":result})
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split};

    #[tokio::test]
    async fn protocol_uses_native_thread_and_turn_ids_for_steering() {
        let (client, server) = duplex(4096);
        let (input, output) = split(client);
        let (server_in, mut server_out) = split(server);
        let service = async move {
            let mut lines = BufReader::new(server_in).lines();
            for expected in [
                "initialize",
                "initialized",
                "thread/resume",
                "turn/start",
                "turn/steer",
            ] {
                let request: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["method"], expected);
                if expected == "thread/resume" {
                    assert_eq!(request["params"]["threadId"], "native");
                }
                if expected == "turn/steer" {
                    assert_eq!(request["params"]["expectedTurnId"], "running");
                    assert_eq!(request["params"]["input"][0]["text"], "followup");
                }
                if let Some(id) = request.get("id") {
                    let result = json!({"thread":{"id":"native"}});
                    server_out
                        .write_all(format!("{}\n", json!({"id":id,"result":result})).as_bytes())
                        .await
                        .unwrap();
                }
            }
        };
        let request = async {
            let turn = ProviderTurn {
                driver: "codex",
                instance: "codex".into(),
                interaction_mode: "default".into(),
                run: "run".into(),
                cwd: ".".into(),
                model: None,
                effort: None,
                disabled_skills: Vec::new(),
                runtime_mode: "read-only".into(),
                native: Some("native".into()),
                last_seen_run: None,
                text: "hello".into(),
                message: json!({}),
            };
            let mut channel = Channel::new(output, BufReader::new(input));
            let (native, start) = prepare(&mut channel, &turn).await.unwrap();
            assert_eq!(start, "3");
            steer(
                &mut channel,
                &native,
                "running",
                &json!({"id":"message","text":"followup"}),
            )
            .await
            .unwrap();
            assert_eq!(channel.frame().await.unwrap()["id"], 3);
            assert_eq!(channel.frame().await.unwrap()["id"], 4);
        };
        tokio::join!(service, request);
    }

    #[test]
    fn permission_denial_grants_no_capabilities() {
        let requested = json!({"network":{"enabled":true}});
        let reply = provider_reply(
            &json!(7),
            "permission",
            &requested,
            &json!({"decision":"decline"}),
        );
        assert_eq!(reply["result"]["permissions"], json!({}));
        let accepted = provider_reply(
            &json!(7),
            "permission",
            &requested,
            &json!({"decision":"accept"}),
        );
        assert_eq!(accepted["result"]["permissions"], requested);
    }
}
