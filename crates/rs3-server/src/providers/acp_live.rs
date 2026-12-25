use super::acp::{acp_update_text, prompt_params, response, AcpClient};
use super::projection::Projection;
use crate::codex_session::Control;
use crate::orchestration_runtime;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::mpsc;

pub(super) async fn run(
    projection: &mut Projection<'_>,
    bin: &str,
    args: &[&str],
    controls: &mut mpsc::Receiver<Control>,
) -> Result<String, String> {
    let turn = projection.turn;
    let cwd = Path::new(&turn.cwd)
        .canonicalize()
        .unwrap_or_else(|_| turn.cwd.clone().into());
    let env = if turn.driver == "antigravity" {
        Some(super::antigravity_install::session_env(
            projection.state,
            &turn.instance,
        )?)
    } else {
        None
    };
    let mut client = AcpClient::spawn_with_env(bin, args, &cwd, env).await?;
    drive(projection, &mut client, &cwd, controls).await
}

async fn drive(
    projection: &mut Projection<'_>,
    client: &mut AcpClient,
    cwd: &Path,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<String, String> {
    let turn = projection.turn;
    let init = client.initialize_for(Some(turn.driver)).await?;
    let mut stream = Stream {
        fx_steering: init.pointer("/agentCapabilities/_meta/fx/steering")
            == Some(&Value::Bool(true)),
        ..Stream::default()
    };
    let mcp_servers = super::provider_mcp_servers(projection, &init);
    let params = json!({"cwd": cwd, "mcpServers": mcp_servers});
    let resume_method = if init["agentCapabilities"]["loadSession"] == true {
        Some("session/load")
    } else if init
        .pointer("/agentCapabilities/sessionCapabilities/resume")
        .is_some_and(Value::is_object)
    {
        Some("session/resume")
    } else {
        None
    };
    let session = if let (Some(native), Some(method)) = (&turn.native, resume_method) {
        let mut resume = params.clone();
        resume["sessionId"] = json!(native);
        stream.attach(projection, client, method, resume).await?;
        native.clone()
    } else {
        let session = stream
            .attach(projection, client, "session/new", params)
            .await?;
        session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("ACP session/new returned no session ID.")?
            .to_owned()
    };
    projection.set_native(&session);
    configure(client, &session, projection).await?;
    let id = client
        .send_request("session/prompt", prompt_params(&session, &turn.text))
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(600),
        stream.collect(projection, client, &session, id, controls),
    )
    .await
    .map_err(|_| "ACP prompt timed out.".to_owned())?;
    result
}

async fn configure(
    client: &mut AcpClient,
    session: &str,
    projection: &Projection<'_>,
) -> Result<(), String> {
    let turn = projection.turn;
    let requested = match (turn.driver, turn.runtime_mode.as_str()) {
        ("fx", "full-access") => Some(("mode", &["full-access"][..])),
        ("fx", "auto") => Some(("mode", &["auto", "code"][..])),
        ("fx", _) => Some(("mode", &["ask"][..])),
        ("kiro", "full-access") => Some(("autopilot", &["on"][..])),
        ("kiro", _) => Some(("autopilot", &["off"][..])),
        ("antigravity", "auto") => Some(("mode", &["auto", "default"][..])),
        ("antigravity", "full-access") => Some(("mode", &["yolo", "default"][..])),
        ("antigravity", "auto-accept-edits") => Some(("mode", &["auto_edit", "default"][..])),
        ("antigravity", _) => Some(("mode", &["default"][..])),
        _ => None,
    };
    if let Some((id, options)) = requested {
        let selected = options
            .iter()
            .find(|value| offered(&client.config_options, id, value));
        if let Some(value) = selected {
            set_option(client, session, id, value).await?;
        } else if turn.driver == "kiro" || (turn.driver == "fx" && !client.config_options.is_null())
        {
            return Err("The agent did not advertise the requested permission mode.".into());
        }
    }
    if let Some(model) = turn
        .model
        .as_deref()
        .filter(|model| !model.eq_ignore_ascii_case("default"))
    {
        let model = if turn.driver == "fx" {
            if let Some((backend, model)) = model.split_once(':') {
                if offered(&client.config_options, "provider", backend) {
                    set_option(client, session, "provider", backend).await?;
                }
                model
            } else {
                model
            }
        } else {
            model
        };
        let option = client
            .config_options
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["id"] == "model")
            .or_else(|| {
                client
                    .config_options
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|option| option["category"] == "model" && option["id"] != "provider")
            })
            .and_then(|option| option["id"].as_str())
            .map(str::to_owned);
        if let Some(option) = option.filter(|option| offered(&client.config_options, option, model))
        {
            set_option(client, session, &option, model).await?;
        }
    }
    if let Some(effort) = turn.effort.as_deref() {
        let id = match turn.driver {
            "fx" => Some("effort"),
            "kiro" => Some("effortLevel"),
            _ => None,
        };
        if let Some(id) = id.filter(|id| offered(&client.config_options, id, effort)) {
            set_option(client, session, id, effort).await?;
        }
    }
    Ok(())
}

fn offered(options: &Value, id: &str, value: &str) -> bool {
    fn contains(options: &Value, value: &str) -> bool {
        options
            .as_array()
            .into_iter()
            .flatten()
            .any(|option| option["value"] == value || contains(&option["options"], value))
    }
    options
        .as_array()
        .into_iter()
        .flatten()
        .any(|option| option["id"] == id && contains(&option["options"], value))
}

async fn set_option(
    client: &mut AcpClient,
    session: &str,
    id: &str,
    value: &str,
) -> Result<(), String> {
    client
        .request(
            "session/set_config_option",
            json!({"sessionId":session,"configId":id,"value":value}),
            30_000,
        )
        .await
        .map(|_| ())
}

type UrlAcceptance = Pin<Box<dyn Future<Output = (Value, bool)> + Send>>;

#[derive(Default)]
struct Stream {
    answer: String,
    thought: String,
    tools: HashMap<String, Map<String, Value>>,
    fx_steering: bool,
    steering: HashMap<u64, String>,
    awaiting_injection: HashMap<String, String>,
    pending: HashMap<String, Pending>,
    auth: FuturesUnordered<UrlAcceptance>,
}

struct UrlAction {
    hub: std::sync::Arc<super::ProviderHub>,
    key: (String, String),
}

impl Drop for UrlAction {
    fn drop(&mut self) {
        if self
            .hub
            .manage
            .url_auth
            .lock()
            .unwrap()
            .remove(&self.key)
            .is_some()
        {
            let _ = self.hub.changes.send(Value::Null);
        }
    }
}

enum Pending {
    Permission {
        id: Value,
        options: Value,
    },
    Choice {
        id: Value,
        question: String,
        options: Value,
    },
    Form {
        id: Value,
        schema: Value,
    },
}

impl Stream {
    async fn attach(
        &mut self,
        projection: &Projection<'_>,
        client: &mut AcpClient,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let id = client.send_request(method, params).await?;
        tokio::time::timeout(Duration::from_secs(if projection.turn.driver=="acpRegistry"{330}else{30}), async {
            loop {
                let frame=tokio::select! {
                    frame=client.next_frame()=>frame?,
                    Some((id,accepted))=self.auth.next(), if !self.auth.is_empty()=>{
                        let action=if accepted{"accept"}else{"decline"};
                        client.send(json!({"jsonrpc":"2.0","id":id,"result":{"action":action}})).await?;
                        continue;
                    }
                };
                if frame["method"]=="elicitation/create" && frame["params"]["mode"]=="url" && !frame["id"].is_null() {
                    self.request(projection,client,&session,"elicitation/create",&frame).await?;
                } else if frame["method"].is_string() && !frame["id"].is_null() {
                    client.reject_request(&frame).await?;
                } else if frame.pointer("/params/update/sessionUpdate")==Some(&json!("config_option_update")) {
                    client.config_options=frame["params"]["update"]["configOptions"].clone();
                } else if frame["id"]==id {
                    let result=response(&frame)?;
                    if result["configOptions"].is_array(){client.config_options=result["configOptions"].clone();}
                    return Ok(result);
                }
            }
        }).await.map_err(|_|format!("ACP {method} timed out."))?
    }

    async fn collect(
        &mut self,
        projection: &mut Projection<'_>,
        client: &mut AcpClient,
        session: &str,
        request_id: u64,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<String, String> {
        loop {
            let frame = tokio::select! {
                frame = client.next_frame() => frame?,
                Some((id, accepted)) = self.auth.next(), if !self.auth.is_empty() => {
                    let action = if accepted { "accept" } else { "decline" };
                    client.send(json!({"jsonrpc":"2.0","id":id,"result":{"action":action}})).await?;
                    continue;
                }
                Some(control) = controls.recv() => {
                    self.control(projection, client, session, control).await?;
                    continue;
                }
            };
            if let Some(method) = frame["method"].as_str() {
                let params = &frame["params"];
                if !frame["id"].is_null() {
                    self.request(projection, client, session, method, &frame)
                        .await?;
                } else if method == "session/update" && params["sessionId"] == session {
                    self.update(projection, &frame)?;
                }
            } else if frame["id"] == request_id {
                let result = response(&frame)?;
                return match result["stopReason"].as_str() {
                    Some("refusal") if self.answer.is_empty() => {
                        Err("The ACP agent declined the request.".into())
                    }
                    Some("cancelled") => Err("The ACP agent cancelled the request.".into()),
                    _ => Ok(std::mem::take(&mut self.answer)),
                };
            } else if let Some(item) = frame["id"]
                .as_u64()
                .and_then(|id| self.steering.remove(&id))
            {
                if projection.turn.driver == "kiro" && frame["result"]["queued"] == true {
                    if let Some(native) = frame["result"]["messageId"].as_str() {
                        self.awaiting_injection.insert(native.to_owned(), item);
                        continue;
                    }
                }
                orchestration_runtime::finish_steer(
                    projection.state,
                    projection.thread,
                    &item,
                    frame["result"].is_object(),
                );
            }
        }
    }

    fn update(&mut self, projection: &mut Projection<'_>, frame: &Value) -> Result<(), String> {
        let update = &frame["params"]["update"];
        let kiro = &update["_meta"]["kiro"];
        if projection.turn.driver == "kiro" {
            if let Some(native) = kiro["messageId"]
                .as_str()
                .filter(|_| kiro["kind"] == "steering_injected")
            {
                if let Some(item) = self.awaiting_injection.remove(native) {
                    orchestration_runtime::finish_steer(
                        projection.state,
                        projection.thread,
                        &item,
                        true,
                    );
                }
            }
            if kiro["agentSubtaskId"].is_string() && kiro["kind"] != "agent-subtask" {
                return Ok(());
            }
        }
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk" | "agent_message") => {
                if let Some(text) = acp_update_text(frame) {
                    self.answer.push_str(text);
                    projection.assistant(&self.answer)?;
                }
            }
            Some("agent_thought_chunk") => {
                if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                    self.thought.push_str(text);
                    projection.item(
                        "thought",
                        "running",
                        json!({"type":"reasoning","text":self.thought}),
                    )?;
                }
            }
            Some("tool_call" | "tool_call_update") => {
                if let Some(id) = update["toolCallId"].as_str() {
                    let tool = self.tools.entry(id.to_owned()).or_default();
                    if let Some(fields) = update.as_object() {
                        tool.extend(
                            fields
                                .iter()
                                .filter(|(_, value)| !value.is_null())
                                .map(|(key, value)| (key.clone(), value.clone())),
                        );
                    }
                    if projection.turn.driver == "fx" && fx_subagent(projection, id, tool)? {
                        return Ok(());
                    }
                    if projection.turn.driver == "kiro" && kiro_subagent(projection, id, tool)? {
                        return Ok(());
                    }
                    let (status, data) = tool_item(tool);
                    projection.item(&format!("tool:{id}"), status, data)?;
                }
            }
            Some("plan") => {
                let entries: Vec<_> = update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(index, entry)| {
                        let step = entry["content"].as_str()?;
                        let status = match entry["status"].as_str() {
                            Some("completed") => "completed",
                            Some("in_progress") => "running",
                            _ => "pending",
                        };
                        Some(json!({"id":index.to_string(),"text":step,"status":status}))
                    })
                    .collect();
                projection.item("plan", "completed", json!({
                    "type":"todo_list","planId":format!("plan:rs3:{}", projection.turn.run),"steps":entries
                }))?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn request(
        &mut self,
        projection: &Projection<'_>,
        client: &mut AcpClient,
        session: &str,
        method: &str,
        frame: &Value,
    ) -> Result<(), String> {
        let params = &frame["params"];
        if method == "session/request_permission" && params["sessionId"] == session {
            let tool = &params["toolCall"];
            if projection.turn.driver == "antigravity" {
                if let Some(question) = tool["toolCallId"]
                    .as_str()
                    .filter(|id| id.starts_with("interaction_"))
                {
                    let options: Vec<_> = params["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|option| {
                            let value = option["optionId"].as_str().filter(|id| !id.is_empty())?;
                            let label = option["name"]
                                .as_str()
                                .filter(|name| !name.trim().is_empty())
                                .unwrap_or(value);
                            Some(json!({"label":label,"description":label,"value":value}))
                        })
                        .collect();
                    if !options.is_empty() {
                        let id = orchestration_runtime::begin(
                            projection.state,
                            projection.thread,
                            &projection.turn.run,
                            "user_input",
                            &json!({"questions":[{"id":question,"header":"Question","question":tool["title"].as_str().unwrap_or("Choose an option."),
                                "options":options}]}),
                            &frame["id"],
                        )?;
                        self.pending.insert(
                            id,
                            Pending::Choice {
                                id: frame["id"].clone(),
                                question: question.to_owned(),
                                options: params["options"].clone(),
                            },
                        );
                        return Ok(());
                    }
                }
            }

            let kind = match tool["kind"].as_str() {
                Some("execute") => "command",
                Some("read" | "search") => "file-read",
                Some("edit" | "delete" | "move") => "file-change",
                _ => "permission",
            };
            let options: Vec<_> = params["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let decision = match option["kind"].as_str()? {
                        "allow_once" => "accept",
                        "allow_always" => "acceptAlways",
                        "reject_once" => "decline",
                        _ => return None,
                    };
                    let decision = if projection.turn.driver == "antigravity" && decision == "acceptAlways" { "acceptForSession" } else { decision };
                    let mut row = json!({"decision":decision,"label":option["name"].as_str().filter(|name| !name.trim().is_empty())?});
                    if let Some(warning) = option["_meta"]["agy.security.warning"]["message"].as_str() {
                        row["warning"] = json!(warning.chars().take(512).collect::<String>());
                    }
                    Some(row)
                })
                .collect();
            let id = orchestration_runtime::begin(
                projection.state,
                projection.thread,
                &projection.turn.run,
                kind,
                &json!({"message":tool["title"],"options":options}),
                &frame["id"],
            )?;
            self.pending.insert(
                id,
                Pending::Permission {
                    id: frame["id"].clone(),
                    options: params["options"].clone(),
                },
            );
            return Ok(());
        }
        if method == "elicitation/create"
            && params["mode"] == "url"
            && projection.turn.driver == "acpRegistry"
        {
            if let Some(url) = params["url"].as_str().filter(|text| text.len() <= 4096) {
                if url::Url::parse(url).is_ok_and(|parsed| {
                    matches!(parsed.scheme(), "https" | "http")
                        && parsed.host_str().is_some()
                        && parsed.username().is_empty()
                        && parsed.password().is_none()
                }) {
                    let id = uuid::Uuid::new_v4().to_string();
                    let key = (projection.turn.instance.clone(), id.clone());
                    let (accept, accepted) = tokio::sync::oneshot::channel();
                    let hub = projection.state.providers.clone();
                    let now = crate::auth::now_ms();
                    let action = json!({
                        "elicitationId":id, "url":url,
                        "message":params["message"].as_str().unwrap_or("Sign in to the provider.").chars().take(1024).collect::<String>(),
                        "createdAt":crate::auth::iso(now),"expiresAt":crate::auth::iso(now + 300_000),
                    });
                    hub.manage
                        .url_auth
                        .lock()
                        .unwrap()
                        .insert(key.clone(), super::manage::UrlAuth { action, accept });
                    let _ = hub.changes.send(Value::Null);
                    let pending = UrlAction { hub, key };
                    let rpc_id = frame["id"].clone();
                    self.auth.push(Box::pin(async move {
                        let accepted = tokio::time::timeout(Duration::from_secs(300), accepted)
                            .await
                            .is_ok_and(|result| result.is_ok());
                        drop(pending);
                        (rpc_id, accepted)
                    }));
                    return Ok(());
                }
            }
        }
        if method == "elicitation/create" && params["mode"] == "form" {
            let schema = &params["requestedSchema"];
            if let Some(questions) = form_questions(schema) {
                let id = orchestration_runtime::begin(
                    projection.state,
                    projection.thread,
                    &projection.turn.run,
                    "user_input",
                    &json!({"questions":questions}),
                    &frame["id"],
                )?;
                self.pending.insert(
                    id,
                    Pending::Form {
                        id: frame["id"].clone(),
                        schema: schema.clone(),
                    },
                );
                return Ok(());
            }
        }
        client.reject_request(frame).await
    }

    async fn control(
        &mut self,
        projection: &Projection<'_>,
        client: &mut AcpClient,
        session: &str,
        control: Control,
    ) -> Result<(), String> {
        match control {
            Control::Reply { request_id, reply } => {
                if let Some(pending) = self.pending.remove(&request_id) {
                    let (id, result) = match pending {
                        Pending::Permission { id, options } => {
                            (id, permission_result(&options, reply["decision"].as_str()))
                        }
                        Pending::Choice {
                            id,
                            question,
                            options,
                        } => {
                            let answer = reply["answers"][&question]
                                .as_str()
                                .or_else(|| reply["answers"][&question][0].as_str());
                            let selected = answer.and_then(|answer| {
                                options
                                    .as_array()?
                                    .iter()
                                    .find(|option| option["optionId"] == answer)?
                                    .get("optionId")?
                                    .as_str()
                            });
                            (
                                id,
                                match selected {
                                    Some(option) => {
                                        json!({"outcome":{"outcome":"selected","optionId":option}})
                                    }
                                    None => json!({"outcome":{"outcome":"cancelled"}}),
                                },
                            )
                        }
                        Pending::Form { id, schema } => {
                            let content =
                                (!matches!(reply["decision"].as_str(), Some("cancel" | "decline")))
                                    .then(|| form_answers(&schema, &reply["answers"]))
                                    .flatten();
                            (
                                id,
                                match content {
                                    Some(content) => json!({"action":"accept","content":content}),
                                    None => json!({"action":"cancel"}),
                                },
                            )
                        }
                    };
                    client
                        .send(json!({"jsonrpc":"2.0","id":id,"result":result}))
                        .await?;
                }
            }
            Control::StopTask { confirmed, .. } => {
                let _ = confirmed.send(false);
            }
            Control::Steer { message, item_id } => {
                let Some(text) = message["text"].as_str() else {
                    return Ok(());
                };
                let request = match projection.turn.driver {
                    "kiro" => Some((
                        "_session/steer",
                        json!({"sessionId":session,"message":text}),
                    )),
                    "fx" if self.fx_steering => {
                        let mut params = prompt_params(session, text);
                        params["_meta"] = json!({"fx":{"steer":true}});
                        Some(("session/prompt", params))
                    }
                    _ => None,
                };
                if let Some((method, params)) = request {
                    let id = client.send_request(method, params).await?;
                    self.steering.insert(id, item_id);
                } else {
                    orchestration_runtime::finish_steer(
                        projection.state,
                        projection.thread,
                        &item_id,
                        false,
                    );
                }
            }
        }
        Ok(())
    }
}

fn fx_subagent(
    projection: &mut Projection<'_>,
    id: &str,
    tool: &Map<String, Value>,
) -> Result<bool, String> {
    let get = |key| tool.get(key).unwrap_or(&Value::Null);
    if get("title") != "subagent" && get("name") != "subagent" {
        return Ok(false);
    }
    let raw = get("rawInput");
    let request = raw.get("request").unwrap_or(raw);
    let Some(prompt) = request["task"]
        .as_str()
        .or_else(|| request["message"].as_str())
    else {
        return Ok(false);
    };
    let text = content_text(get("content"));
    let decoded = serde_json::from_str::<Value>(&text).ok();
    let status = match get("status").as_str() {
        Some("failed") => "failed",
        Some("completed") if decoded.as_ref().is_some_and(|result| result["ok"] == false) => {
            "failed"
        }
        Some("completed") => "completed",
        _ => "running",
    };
    let result = if status == "running" {
        None
    } else {
        decoded
            .as_ref()
            .and_then(|result| {
                result["result"]
                    .as_str()
                    .or_else(|| result["error"]["message"].as_str())
            })
            .or_else(|| (!text.is_empty()).then_some(text.as_str()))
    };
    projection.subagent(id, status, request["agent"].as_str(), prompt, result)?;
    Ok(true)
}

fn kiro_subagent(
    projection: &mut Projection<'_>,
    id: &str,
    tool: &Map<String, Value>,
) -> Result<bool, String> {
    let get = |key| tool.get(key).unwrap_or(&Value::Null);
    if get("_meta")["kiro"]["kind"] != "agent-subtask" {
        return Ok(false);
    }
    let status = match get("status").as_str() {
        Some("failed") => "failed",
        Some("completed") => "completed",
        _ => "running",
    };
    let input = get("rawInput");
    let prompt = input["prompt"]
        .as_str()
        .or_else(|| get("title").as_str())
        .unwrap_or("Kiro sub-agent");
    projection.subagent(
        id,
        status,
        input["name"].as_str(),
        prompt,
        get("rawOutput").as_str(),
    )?;
    Ok(true)
}

fn tool_item(tool: &Map<String, Value>) -> (&'static str, Value) {
    let get = |key| tool.get(key).unwrap_or(&Value::Null);
    let status = match get("status").as_str() {
        Some("pending") => "pending",
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "running",
    };
    let input = get("rawInput");
    let output = tool.get("rawOutput").or_else(|| tool.get("content"));
    let title = get("title")
        .as_str()
        .filter(|title| !title.trim().is_empty());
    let data = match get("kind").as_str() {
        Some("execute") => {
            let input = input["command"]
                .as_str()
                .or_else(|| input["CommandLine"].as_str())
                .or_else(|| input["commandLine"].as_str())
                .or_else(|| input.as_str())
                .or(title)
                .unwrap_or_default();
            let text = output.map(content_text).unwrap_or_default();
            let mut item =
                json!({"type":"command_execution","title":title,"input":input,"output":text});
            if let Some(code) = output.and_then(|value| {
                value["exitCode"]
                    .as_i64()
                    .or_else(|| value["exit_code"].as_i64())
            }) {
                item["exitCode"] = json!(code);
            }
            item
        }
        Some("edit" | "delete" | "move") if get("locations")[0]["path"].as_str().is_some() => {
            json!({
                "type":"file_change","title":title,"fileName":get("locations")[0]["path"],
            })
        }
        _ => {
            json!({"type":"dynamic_tool","title":title,"toolName":title,"input": input,"output":output})
        }
    };
    (status, data)
}

fn content_text(value: &Value) -> String {
    if let Some(text) = value
        .as_str()
        .or_else(|| value["output"].as_str())
        .or_else(|| value["combinedOutput"].as_str())
        .or_else(|| value["combined_output"].as_str())
    {
        return text.to_owned();
    }
    let parts: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.pointer("/content/text").and_then(Value::as_str))
        .collect();
    parts.join("\n")
}

fn permission_result(options: &Value, decision: Option<&str>) -> Value {
    let kinds: &[&str] = match decision {
        Some("accept") => &["allow_once"],
        Some("acceptForSession" | "acceptAlways") => &["allow_always"],
        Some("decline") => &["reject_once"],
        _ => &[],
    };
    let option = kinds.iter().find_map(|kind| {
        options
            .as_array()?
            .iter()
            .find(|option| option["kind"] == *kind)?
            .get("optionId")?
            .as_str()
    });
    match option {
        Some(option_id) => json!({"outcome":{"outcome":"selected","optionId":option_id}}),
        None => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

fn form_options(field: &Value) -> Option<Vec<Value>> {
    let source = if field["type"] == "array" {
        &field["items"]
    } else {
        field
    };
    if let Some(choices) = source["oneOf"]
        .as_array()
        .or_else(|| source["anyOf"].as_array())
    {
        return choices.iter().map(|choice| {
            let value = choice["const"].as_str()?;
            let label = choice["title"].as_str().filter(|title| !title.trim().is_empty())
                .map(str::to_owned).unwrap_or_else(|| if value.trim().is_empty() { json!(value).to_string() } else { value.to_owned() });
            Some(json!({"label":label,"description":choice["description"].as_str().unwrap_or(&label),"value":value}))
        }).collect();
    }
    if let Some(values) = source["enum"].as_array() {
        return values
            .iter()
            .map(|value| {
                let value = value.as_str()?;
                let label = if value.trim().is_empty() {
                    json!(value).to_string()
                } else {
                    value.trim().to_owned()
                };
                Some(json!({"label":label,"description":label,"value":value}))
            })
            .collect();
    }
    match field["type"].as_str()? {
        "boolean" => Some(vec![
            json!({"label":"true","description":"Yes","value":"true"}),
            json!({"label":"false","description":"No","value":"false"}),
        ]),
        "number" | "integer" | "string" => Some(Vec::new()),
        _ => None,
    }
}

fn required(schema: &Value, id: &str) -> bool {
    schema["required"]
        .as_array()
        .is_some_and(|required| required.iter().any(|key| key == id))
}

pub(super) fn form_questions(schema: &Value) -> Option<Vec<Value>> {
    let fields = schema["properties"].as_object()?;
    if fields.is_empty() {
        return None;
    }
    fields.iter().map(|(id, field)| {
        if id.trim().is_empty() || id.trim() != id || field["format"] == "password" { return None; }
        let header = field["title"].as_str().filter(|title| !title.trim().is_empty()).unwrap_or(id);
        let mut options = form_options(field)?;
        let mut labels = std::collections::HashSet::new();
        if options.iter().any(|option| !labels.insert(option["label"].clone().to_string())) {
            for option in &mut options { option["label"] = json!(option["value"].to_string()); }
        }
        let multiple = field["type"] == "array";
        let minimum = field["minItems"].as_u64().unwrap_or(0);
        let maximum = field["maxItems"].as_u64().unwrap_or(options.len() as u64);
        if multiple && (maximum == 0 || minimum > maximum || minimum > options.len() as u64) {
            return None;
        }
        let mut question = json!({"id":id,"question":field["description"].as_str().filter(|text| !text.trim().is_empty()).unwrap_or(header),
            "header":header,"options":options,"isOther":options.is_empty(),"multiSelect":multiple,
            "required":required(schema,id) && (!multiple || minimum>0)});
        if multiple {
            question["minSelections"] = json!(minimum);
            question["maxSelections"] = json!(maximum);
        }
        Some(question)
    }).collect()
}

pub(super) fn form_answers(schema: &Value, answers: &Value) -> Option<Value> {
    let mut result = Map::new();
    for (id, field) in schema["properties"].as_object()? {
        if let Some(value) = typed_answer(field, &answers[id]) {
            result.insert(id.clone(), value);
        } else if required(schema, id) {
            return None;
        }
    }
    Some(Value::Object(result))
}

fn typed_answer(field: &Value, answer: &Value) -> Option<Value> {
    let options = form_options(field)?;
    let allowed = |text: &str| options.iter().any(|option| option["value"] == text);
    if field["type"] == "array" {
        let answers = answer.as_array()?;
        let mut selected = Vec::new();
        for answer in answers {
            if let Some(value) = answer
                .as_str()
                .filter(|value| allowed(value) && !selected.contains(value))
            {
                selected.push(value);
            }
        }
        let count = selected.len() as u64;
        return ((answers.is_empty() || count > 0)
            && count >= field["minItems"].as_u64().unwrap_or(0)
            && count <= field["maxItems"].as_u64().unwrap_or(u64::MAX))
        .then(|| json!(selected));
    }
    let text = answer.as_str().or_else(|| answer[0].as_str())?;
    match field["type"].as_str()? {
        "string"
            if (options.is_empty() || allowed(text))
                && text.chars().count() as u64 >= field["minLength"].as_u64().unwrap_or(0) =>
        {
            Some(json!(text))
        }
        "boolean" => Some(json!(text.parse::<bool>().ok()?)),
        "integer" => Some(json!(text.trim().parse::<i64>().ok()?)),
        "number" => Some(json!(serde_json::Number::from_f64(
            text.trim().parse::<f64>().ok()?
        )?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_titled_multiselect_returns_the_native_values() {
        let transcript = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/acp_titled_multiselect/registry_transcript.ndjson");
        let frame = transcript
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| {
                row["frame"]["method"] == "elicitation/create" && row["type"] == "emit_inbound"
            })
            .unwrap();
        let schema = &frame["frame"]["params"]["requestedSchema"];
        let questions = form_questions(schema).unwrap();
        let question = &questions[0];
        let field = question["id"].as_str().unwrap();
        let choices = question["options"].as_array().unwrap();
        let selected = vec![choices[0]["value"].clone()];
        let response = form_answers(schema, &json!({field:selected})).unwrap();
        assert_eq!(question["multiSelect"], true);
        assert!(choices[0]["label"] != choices[0]["value"]);
        assert_eq!(response[field], json!(selected));
        assert!(form_answers(schema, &json!({field:["unknown"]})).is_none());
    }

    #[test]
    fn kiro_approval_passes_native_option_id_and_cancel_stays_cancelled() {
        let transcript = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/tool_call_read_only_on_request/kiro_transcript.ndjson");
        let frame = transcript
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| {
                row["frame"]["method"] == "session/request_permission"
                    && row["type"] == "emit_inbound"
            })
            .unwrap();
        let options = &frame["frame"]["params"]["options"];
        let allow = options
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["kind"] == "allow_once")
            .unwrap();
        assert_eq!(
            permission_result(options, Some("accept"))["outcome"]["optionId"],
            allow["optionId"]
        );
        assert_eq!(
            permission_result(options, Some("cancel"))["outcome"]["outcome"],
            "cancelled"
        );
    }
    #[tokio::test]
    async fn recorded_kiro_permission_and_tool_updates_use_the_live_projection() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let tape = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/tool_call_read_only_on_request/kiro_transcript.ndjson");
        let frames: Vec<_> = tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "emit_inbound")
            .map(|row| row["frame"].clone())
            .collect();
        let init = frames
            .iter()
            .find(|frame| frame["method"] == "initialize")
            .unwrap()["result"]
            .clone();
        let new = frames
            .iter()
            .find(|frame| frame["method"] == "session/new")
            .unwrap()["result"]
            .clone();
        let config = frames
            .iter()
            .find(|frame| frame["method"] == "session/set_config_option")
            .unwrap()["result"]
            .clone();
        let native = new["sessionId"].as_str().unwrap();
        let approval = frames
            .iter()
            .find(|frame| frame["method"] == "session/request_permission")
            .unwrap()["params"]
            .clone();
        let updates: Vec<_> = frames
            .iter()
            .filter(|frame| {
                frame["method"] == "session/update"
                    && matches!(
                        frame
                            .pointer("/params/update/sessionUpdate")
                            .and_then(Value::as_str),
                        Some("tool_call" | "tool_call_update" | "agent_message_chunk")
                    )
            })
            .map(|frame| frame["params"].clone())
            .collect();
        let (state, home) = super::super::tests::test_state();
        let time = crate::threads::now();
        state
            .db
            .mutate_project(
                &json!({"type":"project.create","commandId":"create-project","projectId":"scratch",
            "workspaceRoot":home,"title":"Scratch"}),
                &time,
            )
            .unwrap();
        let thread = json!({"id":"kiro-replay","projectId":"scratch","providerInstanceId":"kiro",
            "createdAt":time,"updatedAt":time,"runtimeMode":"approval-required","modelSelection":{"instanceId":"kiro","model":"default"}});
        state
            .db
            .create_thread(&thread, "create-thread", &time)
            .unwrap();
        let message = json!({"id":"user-1","text":"Read the fixture.","attachments":[]});
        let (_, run) = crate::db::Database::insert_user_turn(
            &state.db.conn.lock().unwrap(),
            &thread,
            "kiro-replay",
            "user-1",
            &message,
            "dispatch",
            "running",
            &time,
        )
        .unwrap();
        let record = state.db.thread_projection("kiro-replay").unwrap()["runs"][0].clone();
        let turn = crate::threads::ProviderTurn::new(&state, &thread, &record, &message, "");
        let mut projection = Projection::new(&state, "kiro-replay", &turn).unwrap();
        let (mut client, peer) = AcpClient::pair();
        let (reader, mut writer) = tokio::io::split(peer);
        let mut reader = BufReader::new(reader).lines();
        let (control, mut controls) = mpsc::channel(8);
        let mut changes = state.thread_changes.subscribe();
        let replay = async {
            for (method, result) in [
                ("initialize", init),
                ("session/new", new.clone()),
                ("session/set_config_option", config),
            ] {
                let frame: Value =
                    serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(frame["method"], method);
                if method == "session/set_config_option" {
                    assert_eq!(frame["params"]["value"], "off");
                }
                crate::providers::process::write_line(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","id":frame["id"],"result":result}).to_string(),
                )
                .await
                .unwrap();
            }
            let prompt: Value =
                serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(prompt["method"], "session/prompt");
            let mut params = approval.clone();
            params["sessionId"] = json!(native);
            crate::providers::process::write_line(&mut writer,&json!({"jsonrpc":"2.0","id":23,"method":"session/request_permission","params":params}).to_string()).await.unwrap();
            let pending = loop {
                let (_, event) = changes.recv().await.unwrap();
                if let Some(request) = event["projection"]["runtimeRequests"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|request| request["status"] == "pending")
                {
                    break request.clone();
                }
            };
            let full = state.db.thread_projection("kiro-replay").unwrap();
            orchestration_runtime::respond(&state,"kiro-replay",
                &json!({"type":"runtime-request.respond","threadId":"kiro-replay","commandId":"approve","requestId":pending["id"],"decision":"accept"}),
                &pending,&full,&control).unwrap();
            let reply: Value =
                serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            let option = params["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["kind"] == "allow_once")
                .unwrap();
            assert_eq!(reply["id"], 23);
            assert_eq!(reply["result"]["outcome"]["optionId"], option["optionId"]);
            for mut params in updates {
                params["sessionId"] = json!(native);
                crate::providers::process::write_line(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","method":"session/update","params":params}).to_string(),
                )
                .await
                .unwrap();
            }
            crate::providers::process::write_line(
                &mut writer,
                &json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}})
                    .to_string(),
            )
            .await
            .unwrap();
        };
        let cwd = home.join("workspace");
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                drive(&mut projection, &mut client, &cwd, &mut controls),
                replay
            )
        })
        .await
        .unwrap();
        let answer = result.unwrap();
        projection.settle("completed");
        drop(projection);
        let time = crate::threads::now();
        state
            .db
            .add_assistant_message("kiro-replay", &run, &answer, "completed", &time)
            .unwrap();
        let projected = state.db.thread_projection("kiro-replay").unwrap();
        assert_eq!(projected["runtimeRequests"][0]["status"], "resolved");
        assert_eq!(
            projected["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "assistant")
                .count(),
            1
        );
        assert!(projected["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| matches!(
                item["type"].as_str(),
                Some("dynamic_tool" | "file_change" | "command_execution")
            )));
    }
    #[test]
    fn recorded_kiro_subagent_has_a_child_thread() {
        let tape=include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/subagent/kiro_transcript.ndjson");
        let (state, home) = super::super::tests::test_state();
        let turn = super::super::tests::turn_fixture(&state, &home, "kiro");
        let mut projection = Projection::new(&state, "provider-replay", &turn).unwrap();
        let mut stream = Stream::default();
        for row in tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            let frame = &row["frame"];
            if row["type"] == "emit_inbound" && frame["method"] == "session/update" {
                stream.update(&mut projection, frame).unwrap();
            }
        }
        projection.settle("completed");
        let parent = state.db.thread_projection("provider-replay").unwrap();
        let task = parent["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["childThreadId"].is_string())
            .unwrap();
        let child = state
            .db
            .thread_projection(task["childThreadId"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            child["thread"]["lineage"]["parentThreadId"],
            "provider-replay"
        );
        assert!(child["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"));
    }

    #[tokio::test]
    async fn registry_url_elicitation_uses_the_live_acceptance_rpc() {
        let (state, home) = super::super::tests::test_state();
        let turn = super::super::tests::turn_fixture(&state, &home, "acpRegistry");
        let projection = Projection::new(&state, "provider-replay", &turn).unwrap();
        let mut stream = Stream::default();
        let (mut client, _peer) = AcpClient::pair();
        let frame = json!({"jsonrpc":"2.0","id":"browser-auth","method":"elicitation/create","params":{
            "mode":"url","elicitationId":"provider-auth","url":"https://example.test/authorize","message":"Sign in to the test agent."
        }});
        stream
            .request(
                &projection,
                &mut client,
                "native",
                "elicitation/create",
                &frame,
            )
            .await
            .unwrap();
        let mut row = json!({"driver":"acpRegistry","auth":{"status":"unauthenticated"}});
        state.providers.apply_live_state("acpRegistry", &mut row);
        assert!(row["auth"]["action"]["elicitationId"].is_string());
        assert_eq!(
            row["auth"]["action"]["url"],
            "https://example.test/authorize"
        );
        let result = super::super::manage::accept_acp_url_auth(
            &state.providers,
            &json!({
                "instanceId":"acpRegistry","elicitationId":row["auth"]["action"]["elicitationId"]
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["accepted"], true);
        assert_eq!(
            stream.auth.next().await,
            Some((json!("browser-auth"), true))
        );
    }
    #[test]
    fn recorded_fx_subagent_publishes_task_and_result() {
        let tape=include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/fx_subagent/fx_transcript.ndjson");
        let (state, home) = super::super::tests::test_state();
        let turn = super::super::tests::turn_fixture(&state, &home, "fx");
        let mut projection = Projection::new(&state, "provider-replay", &turn).unwrap();
        let mut stream = Stream::default();
        for row in tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            let frame = &row["frame"];
            if row["type"] == "emit_inbound" && frame["method"] == "session/update" {
                stream.update(&mut projection, frame).unwrap();
            }
        }
        projection.settle("completed");
        let parent = state.db.thread_projection("provider-replay").unwrap();
        let task = parent["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["status"] == "completed")
            .unwrap();
        assert!(task["result"]
            .as_str()
            .is_some_and(|result| !result.is_empty()));
    }
}
