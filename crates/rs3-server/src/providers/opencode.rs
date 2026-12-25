use super::{process, projection::Projection, InstanceConfig};
use crate::codex_session::Control;
use crate::orchestration_runtime;
use reqwest::{Client, Method, Response, Url};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Clone)]
struct Host {
    http: Client,
    base: Url,
    cwd: String,
    password: Option<String>,
    v2: bool,
}

impl Host {
    fn request(&self, method: Method, path: &[&str]) -> Result<reqwest::RequestBuilder, String> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| "Invalid OpenCode URL.")?
            .pop_if_empty()
            .extend(path);
        let mut request = self.http.request(method, url);
        request = if self.v2 {
            request.query(&[("location[directory]", &self.cwd)])
        } else {
            request.query(&[("directory", &self.cwd)])
        };
        if let Some(password) = &self.password {
            request = request.basic_auth("opencode", Some(password));
        }
        Ok(request)
    }

    async fn call(
        &self,
        method: Method,
        path: &[&str],
        body: Option<Value>,
    ) -> Result<Value, String> {
        let mut request = self.request(method, path)?.timeout(Duration::from_secs(30));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| "Could not reach OpenCode.")?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("OpenCode returned HTTP {status}."));
        }
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let result: Value = response
            .json()
            .await
            .map_err(|_| "Invalid OpenCode response.")?;
        Ok(if self.v2 {
            result.get("data").cloned().unwrap_or(result)
        } else {
            result
        })
    }

    async fn connect(&mut self, local: bool) -> Result<(), String> {
        let attempts = if local { 40 } else { 1 };
        for _ in 0..attempts {
            self.v2 = true;
            if self
                .call(Method::GET, &["api", "info"], None)
                .await
                .is_ok_and(|info| {
                    info["pid"].is_u64()
                        && info["version"]
                            .as_str()
                            .is_some_and(|version| version.starts_with("2."))
                })
            {
                return Ok(());
            }
            self.v2 = false;
            if self
                .call(Method::GET, &["global", "health"], None)
                .await
                .is_ok_and(|info| info["healthy"] == true && info["version"].is_string())
            {
                return Ok(());
            }
            if local {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        Err("OpenCode did not become ready.".into())
    }
}

struct Interrupt {
    host: Host,
    session: String,
    active: bool,
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        if self.active {
            let host = self.host.clone();
            let id = self.session.clone();
            tokio::spawn(async move {
                let route = if host.v2 {
                    vec!["api", "session", &id, "interrupt"]
                } else {
                    vec!["session", &id, "abort"]
                };
                let _ = host.call(Method::POST, &route, None).await;
            });
        }
    }
}

type OwnedProcess = (tokio::process::Child, crate::threads::TurnProcessTree);

async fn connect(
    config: &InstanceConfig,
    cwd: &str,
) -> Result<(Host, Option<OwnedProcess>), String> {
    let mut child = None;
    let password;
    let (base, local) = if let Some(url) = config.string("serverUrl") {
        password = config.string("serverPassword");
        (url, false)
    } else {
        let port = process::free_port()?;
        password = Some(uuid::Uuid::new_v4().simple().to_string());
        let mut command = process::command_for(&config.binary("opencode"));
        command
            .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")])
            .env(
                "OPENCODE_SERVER_PASSWORD",
                password.as_deref().unwrap_or_default(),
            )
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        child = Some(process::spawn_turn(&mut command)?);
        (format!("http://127.0.0.1:{port}"), true)
    };
    let base = Url::parse(&base).map_err(|_| "Invalid OpenCode server URL.")?;
    if !matches!(base.scheme(), "http" | "https")
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return Err("Invalid OpenCode server URL.".into());
    }
    let mut host = Host {
        http: Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Could not configure OpenCode transport.")?,
        base,
        cwd: cwd.to_owned(),
        password,
        v2: false,
    };
    host.connect(local).await?;
    Ok((host, child))
}

pub(crate) async fn rewind_opencode(
    config: &InstanceConfig,
    cwd: &str,
    native: &str,
    boundary: &str,
) -> Result<Option<String>, String> {
    let (host, _child) = connect(config, cwd).await?;
    if host.v2 {
        let message = host
            .call(
                Method::GET,
                &["api", "session", native, "message", boundary],
                None,
            )
            .await?;
        if message["type"] != "user" {
            return Err("The OpenCode rewind boundary is unavailable.".into());
        }
        let result = async {
            host.call(
                Method::POST,
                &["api", "session", native, "revert", "stage"],
                Some(json!({"messageID":boundary,"files":false})),
            )
            .await?;
            host.call(
                Method::POST,
                &["api", "session", native, "revert", "commit"],
                None,
            )
            .await
        }
        .await;
        if result.is_err() {
            let _ = host
                .call(Method::DELETE, &["api", "session", native, "revert"], None)
                .await;
        }
        result.map(|_| None)
    } else {
        let messages = host
            .call(Method::GET, &["session", native, "message"], None)
            .await?;
        let native_messages = messages
            .as_array()
            .ok_or("Could not read OpenCode conversation.")?;
        let boundary_index = native_messages
            .iter()
            .position(|message| {
                message["info"]["id"] == boundary && message["info"]["role"] == "user"
            })
            .ok_or("The OpenCode rewind boundary is unavailable.")?;
        let fork = host
            .call(
                Method::POST,
                &["session", native, "fork"],
                Some(json!({"messageID":boundary})),
            )
            .await?;
        let id = fork["id"]
            .as_str()
            .ok_or("OpenCode did not return a forked session.")?;
        let retained = host
            .call(Method::GET, &["session", id, "message"], None)
            .await?;
        if retained
            .as_array()
            .is_none_or(|messages| messages.len() != boundary_index)
        {
            return Err("OpenCode did not preserve the requested rewind boundary.".into());
        }
        Ok(Some(id.to_owned()))
    }
}

async fn inject_mcp(host: &Host, projection: &Projection<'_>) {
    let session = format!("session:rs3:{}", projection.turn.run);
    for server in
        crate::mcp_gateway::provider_servers(projection.state, projection.thread, &session)
    {
        let Some(name) = server["name"].as_str() else {
            continue;
        };
        let headers: serde_json::Map<String, Value> = server["headers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|header| {
                Some((header["name"].as_str()?.to_owned(), header["value"].clone()))
            })
            .collect();
        let config = json!({"type":"remote","url":server["url"],"headers":headers,"oauth":false});
        if host.v2 {
            let _ = host
                .call(
                    Method::PUT,
                    &["api", "experimental", "mcp", name],
                    Some(json!({"config":config})),
                )
                .await;
        } else {
            let _ = host
                .call(
                    Method::POST,
                    &["mcp"],
                    Some(json!({"name":name,"config":config})),
                )
                .await;
        }
    }
}

pub(super) async fn run(
    config: &InstanceConfig,
    projection: &mut Projection<'_>,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<(String, String), String> {
    let turn = projection.turn;
    let (host, child) = connect(config, &turn.cwd).await?;
    if child.is_some() {
        inject_mcp(&host, projection).await;
    }
    let events_path: &[&str] = if host.v2 {
        &["api", "event"]
    } else {
        &["event"]
    };
    let response = tokio::time::timeout(
        Duration::from_secs(15),
        host.request(Method::GET, events_path)?
            .header("Accept", "text/event-stream")
            .send(),
    )
    .await
    .map_err(|_| "OpenCode event stream did not open.")?
    .and_then(Response::error_for_status)
    .map_err(|_| "OpenCode event stream did not open.")?;
    let rules = permission_rules(
        turn.runtime_mode.as_str(),
        host.v2,
        turn.interaction_mode == "plan",
        &turn.disabled_skills,
    );
    let model = turn
        .model
        .as_deref()
        .and_then(|model| model.split_once('/'));
    let model = model.map(|(provider, id)| {
        if host.v2 {
            json!({"providerID":provider,"id":id})
        } else {
            json!({"providerID":provider,"modelID":id})
        }
    });
    let directory = &turn.cwd;
    let prefix = if host.v2 {
        vec!["api", "session"]
    } else {
        vec!["session"]
    };
    let session = if let Some(native) = &turn.native {
        let mut path = prefix.clone();
        path.push(native);
        let old = host.call(Method::GET, &path, None).await?;
        if old["id"] != native.as_str() {
            return Err("OpenCode returned an unrelated session.".into());
        }
        let body = if host.v2 {
            json!({"permissions":rules})
        } else {
            json!({"permission":rules})
        };
        host.call(Method::PATCH, &path, Some(body)).await?;
        native.clone()
    } else {
        let body = if host.v2 {
            let mut body = json!({"permissions":rules,"location":{"directory":directory}});
            if let Some(model) = &model {
                body["model"] = model.clone();
            }
            body
        } else {
            json!({"permission":rules})
        };
        let session = host.call(Method::POST, &prefix, Some(body)).await?;
        session["id"]
            .as_str()
            .ok_or("OpenCode did not return a session ID.")?
            .to_owned()
    };
    projection.set_native(&session);
    let mut guard = Interrupt {
        host: host.clone(),
        session: session.clone(),
        active: true,
    };
    let mut path = prefix.clone();
    path.push(&session);
    if host.v2 && turn.native.is_some() && model.is_some() {
        let mut model_path = path.clone();
        model_path.push("model");
        host.call(Method::POST, &model_path, Some(json!({"model":model})))
            .await?;
    }
    path.push(if host.v2 { "prompt" } else { "prompt_async" });
    let prompt_id = message_id();
    let prompt = if host.v2 {
        json!({"id":prompt_id,"text":turn.text})
    } else {
        let mut prompt = json!({"messageID":prompt_id,"parts":[{"type":"text","text":turn.text}]});
        if let Some(model) = model {
            prompt["model"] = model;
        }
        prompt
    };
    host.call(Method::POST, &path, Some(prompt)).await?;
    projection.set_native_turn(&prompt_id)?;
    let mut stream = Turn {
        permissions: rules,
        ..Turn::default()
    };
    let mut events = Events {
        response,
        pending: Vec::new(),
        frames: VecDeque::new(),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(600),
        stream.collect(projection, &host, &mut events, &session, controls),
    )
    .await
    .map_err(|_| "OpenCode turn timed out.")?;
    if result.is_ok() {
        guard.active = false;
    }
    if let Some((mut child, _tree)) = child {
        let _ = child.kill().await;
    }
    Ok((session, result?))
}

fn message_id() -> String {
    format!(
        "msg_{:012x}{}",
        (crate::auth::now_ms() as u64) << 12,
        uuid::Uuid::new_v4().simple()
    )
}

fn permission_rules(mode: &str, v2: bool, plan: bool, disabled_skills: &[String]) -> Value {
    let mut rows = Vec::new();
    if v2 {
        let mut rules = vec![("*", "allow")];
        if mode != "full-access" {
            rules.extend([
                ("shell", "ask"),
                (
                    "edit",
                    if mode == "auto-accept-edits" {
                        "allow"
                    } else {
                        "ask"
                    },
                ),
                ("external_directory", "ask"),
                ("webfetch", "ask"),
                ("websearch", "ask"),
            ]);
        }
        if plan {
            rules.push(("edit", "deny"));
        }
        rows.extend(
            rules
                .into_iter()
                .map(|(action, effect)| json!({"action":action,"resource":"*","effect":effect})),
        );
        rows.extend(
            disabled_skills
                .iter()
                .map(|name| json!({"action":"skill","resource":name,"effect":"deny"})),
        );
    } else {
        let effect = if mode == "full-access" {
            "allow"
        } else {
            "ask"
        };
        rows.push(json!({"permission":"*","pattern":"*","action":effect}));
        rows.push(json!({"permission":"external_directory","pattern":"*","action":effect}));
        if mode != "full-access" {
            rows.extend(
                [
                    "question",
                    "read",
                    "glob",
                    "grep",
                    "lsp",
                    "todowrite",
                    "task",
                    "skill",
                ]
                .into_iter()
                .map(|permission| json!({"permission":permission,"pattern":"*","action":"allow"})),
            );
            for (pattern, action) in [
                ("*.env", "ask"),
                ("*.env.*", "ask"),
                ("*.env.example", "allow"),
            ] {
                rows.push(json!({"permission":"read","pattern":pattern,"action":action}));
            }
        }
        if mode == "auto-accept-edits" || plan {
            rows.push(
                json!({"permission":"edit","pattern":"*","action":if plan{"deny"}else{"allow"}}),
            );
        }
        rows.extend(
            disabled_skills
                .iter()
                .map(|name| json!({"permission":"skill","pattern":name,"action":"deny"})),
        );
    }
    Value::Array(rows)
}

struct Events {
    response: Response,
    pending: Vec<u8>,
    frames: VecDeque<Value>,
}

impl Events {
    async fn next(&mut self) -> Result<Value, String> {
        loop {
            if let Some(frame) = self.frames.pop_front() {
                return Ok(frame);
            }
            let chunk = self
                .response
                .chunk()
                .await
                .map_err(|_| "OpenCode event stream was lost.")?
                .ok_or("OpenCode event stream closed before the turn settled.")?;
            self.pending.extend(chunk);
            while let Some((end, separator)) = boundary(&self.pending) {
                let packet: Vec<_> = self.pending.drain(..end + separator).collect();
                let Ok(packet) = std::str::from_utf8(&packet) else {
                    continue;
                };
                let data = packet
                    .lines()
                    .filter_map(|line| {
                        line.strip_prefix("data:")
                            .map(|line| line.strip_prefix(' ').unwrap_or(line))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Ok(frame) = serde_json::from_str::<Value>(&data) {
                    self.frames.push_back(frame);
                }
            }
            if self.pending.len() > 8 * 1024 * 1024 {
                return Err("OpenCode sent an oversized event.".into());
            }
        }
    }
}

fn boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer
        .windows(2)
        .position(|bytes| bytes == b"\n\n")
        .map(|index| (index, 2));
    let crlf = buffer
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .map(|index| (index, 4));
    lf.into_iter().chain(crlf).min()
}

#[derive(Default)]
struct Turn {
    answer: String,
    parts: HashMap<String, Value>,
    order: Vec<String>,
    requests: HashMap<String, (String, Value)>,
    roles: HashMap<String, String>,
    children: HashSet<String>,
    permissions: Value,
    started: bool,
}

impl Turn {
    async fn collect(
        &mut self,
        projection: &mut Projection<'_>,
        host: &Host,
        events: &mut Events,
        session: &str,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<String, String> {
        loop {
            let frame = tokio::select! {
                frame = events.next() => frame?,
                Some(control) = controls.recv() => {
                    self.respond(projection,host,session,control).await?;
                    continue;
                }
            };
            let event = frame.get("payload").unwrap_or(&frame);
            let kind = event["type"].as_str().unwrap_or_default();
            let data = if host.v2 {
                &event["data"]
            } else {
                &event["properties"]
            };
            let scope = data["sessionID"]
                .as_str()
                .or_else(|| data["part"]["sessionID"].as_str())
                .or_else(|| data["info"]["sessionID"].as_str())
                .or_else(|| data["form"]["sessionID"].as_str());
            let Some(scope) = scope else { continue };
            if scope != session {
                if kind == "session.created"
                    && data["parentID"]
                        .as_str()
                        .is_some_and(|parent| parent == session || self.children.contains(parent))
                {
                    self.children.insert(scope.to_owned());
                }
                if self.children.contains(scope)
                    && matches!(kind, "permission.asked" | "question.asked" | "form.created")
                {
                    let request = if kind == "form.created" {
                        &data["form"]
                    } else {
                        data
                    };
                    self.request(projection, kind, request)?;
                }
                continue;
            }
            match kind {
                "session.execution.started" => self.started = true,
                "session.status" if data["status"]["type"] == "busy" => self.started = true,
                "message.updated" => {
                    let info = &data["info"];
                    if let (Some(id), Some(role)) = (info["id"].as_str(), info["role"].as_str()) {
                        self.roles.insert(id.to_owned(), role.to_owned());
                    }
                    if info["role"] == "assistant" {
                        self.started = true;
                    }
                    if info["role"] == "assistant" && info["error"].is_object() {
                        return Err(open_code_error(&info["error"]));
                    }
                }
                "message.part.updated" => {
                    let part = &data["part"];
                    if let Some(id) = part["id"].as_str() {
                        if part["messageID"]
                            .as_str()
                            .and_then(|id| self.roles.get(id))
                            .is_some_and(|role| role == "user")
                        {
                            continue;
                        }
                        self.part(projection, id, part.clone())?;
                    }
                }
                "message.part.delta" if data["field"] == "text" => {
                    if let (Some(id), Some(delta)) =
                        (data["partID"].as_str(), data["delta"].as_str())
                    {
                        if let Some(mut part) = self.parts.get(id).cloned() {
                            part["text"] = json!(format!(
                                "{}{delta}",
                                part["text"].as_str().unwrap_or_default()
                            ));
                            self.part(projection, id, part)?;
                        }
                    }
                }
                "session.text.started"
                | "session.text.delta"
                | "session.text.ended"
                | "session.reasoning.started"
                | "session.reasoning.delta"
                | "session.reasoning.ended" => {
                    let item_type = if kind.starts_with("session.text.") {
                        "text"
                    } else {
                        "reasoning"
                    };
                    let id = format!(
                        "{}:{item_type}:{}",
                        data["assistantMessageID"], data["ordinal"]
                    );
                    let previous = self
                        .parts
                        .get(&id)
                        .and_then(|part| part["text"].as_str())
                        .unwrap_or_default();
                    let text = data["text"].as_str().map(str::to_owned).unwrap_or_else(|| {
                        format!("{previous}{}", data["delta"].as_str().unwrap_or_default())
                    });
                    self.part(projection, &id, json!({"type":item_type,"text":text}))?;
                }
                "session.tool.input.started"
                | "session.tool.called"
                | "session.tool.success"
                | "session.tool.failed" => {
                    if let Some(id) = data["id"].as_str() {
                        let mut part = self.parts.get(id).cloned().unwrap_or_else(
                            || json!({"type":"tool","tool":data["name"],"state":{}}),
                        );
                        if let Some(input) = data.get("input") {
                            part["state"]["input"] = input.clone();
                        }
                        if let Some(output) = data.get("content") {
                            part["state"]["output"] = output.clone();
                        }
                        if let Some(metadata) = data.get("metadata") {
                            part["state"]["metadata"] = metadata.clone();
                        }
                        part["state"]["status"] = json!(match kind {
                            "session.tool.success" => "completed",
                            "session.tool.failed" => "error",
                            _ => "running",
                        });
                        self.part(projection, id, part)?;
                    }
                }
                "permission.asked" | "question.asked" | "form.created" => {
                    let payload = if kind == "form.created" {
                        &data["form"]
                    } else {
                        data
                    };
                    self.request(projection, kind, payload)?;
                }
                "session.idle" | "session.execution.succeeded" if self.started => {
                    return Ok(std::mem::take(&mut self.answer))
                }
                "session.status" if self.started && data["status"]["type"] == "idle" => {
                    return Ok(std::mem::take(&mut self.answer))
                }
                "session.error" | "session.execution.failed" => {
                    return Err(open_code_error(&data["error"]))
                }
                "session.execution.interrupted" => {
                    return Err("OpenCode interrupted the turn.".into())
                }
                _ => {}
            }
        }
    }

    fn part(
        &mut self,
        projection: &mut Projection<'_>,
        id: &str,
        part: Value,
    ) -> Result<(), String> {
        if !self.parts.contains_key(id) {
            self.order.push(id.to_owned());
        }
        self.parts.insert(id.to_owned(), part.clone());
        let item_key = format!("part:{id}");
        match part["type"].as_str() {
            Some("text") if part["synthetic"] != true && part["ignored"] != true => {
                self.answer = self
                    .order
                    .iter()
                    .filter_map(|id| self.parts.get(id))
                    .filter(|part| {
                        part["type"] == "text"
                            && part["synthetic"] != true
                            && part["ignored"] != true
                    })
                    .filter_map(|part| part["text"].as_str())
                    .collect();
                projection.assistant(&self.answer)
            }
            Some("reasoning") => projection.item(
                &item_key,
                "running",
                json!({"type":"reasoning","text":part["text"].as_str().unwrap_or_default()}),
            ),
            Some("tool") => {
                let state = &part["state"];
                let name = part["tool"].as_str().filter(|name| !name.trim().is_empty());
                let status = match state["status"].as_str() {
                    Some("completed") => "completed",
                    Some("error") => "failed",
                    _ => "running",
                };
                if matches!(name, Some("task" | "subagent")) {
                    if let Some(child) = state["metadata"]["sessionId"].as_str() {
                        self.children.insert(child.to_owned());
                    }
                    if let Some(prompt) = state["input"]["prompt"].as_str() {
                        let output = tool_output(&state["output"]);
                        let agent = state["input"]["agent"]
                            .as_str()
                            .or_else(|| state["input"]["subagent_type"].as_str());
                        return projection.subagent(
                            &item_key,
                            status,
                            agent,
                            prompt,
                            (!output.is_empty()).then_some(output.as_str()),
                        );
                    }
                }
                let item = if name == Some("bash") || name == Some("shell") {
                    json!({"type":"command_execution","title":name,"input":state["input"]["command"].as_str().unwrap_or_default(),
                        "output":tool_output(&state["output"])})
                } else {
                    json!({"type":"dynamic_tool","title":name,"toolName":name,"input":state["input"],"output":state["output"]})
                };
                projection.item(&item_key, status, item)
            }
            _ => Ok(()),
        }
    }

    fn request(
        &mut self,
        projection: &Projection<'_>,
        kind: &str,
        native: &Value,
    ) -> Result<(), String> {
        let id = native["id"]
            .as_str()
            .ok_or("OpenCode request was missing its native ID.")?;
        if self.requests.values().any(|(_, data)| data["id"] == id) {
            return Ok(());
        }
        let (request_kind, data) = if kind == "question.asked" || kind == "form.created" {
            let questions: Vec<_> = if kind == "question.asked" {
                native["questions"].as_array().into_iter().flatten().enumerate().map(|(index,question)|
                    json!({"id":index.to_string(),"question":question["question"],"header":question["header"],
                        "options":question["options"],"isOther":question["custom"] != false,"multiSelect":question["multiple"] == true})).collect()
            } else {
                form_questions(native).ok_or("OpenCode sent a form this client cannot display.")?
            };
            ("user_input", json!({"questions":questions}))
        } else {
            let action = native["permission"]
                .as_str()
                .or_else(|| native["action"].as_str())
                .unwrap_or_default();
            let request_kind = match action {
                "edit" | "write" | "apply_patch" => "file-change",
                "read" | "glob" | "grep" | "external_directory" => "file-read",
                _ => "command",
            };
            let patterns = native["patterns"]
                .as_array()
                .or_else(|| native["resources"].as_array());
            let prompt = patterns
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            (
                request_kind,
                json!({"message":if prompt.is_empty(){action}else{&prompt},"options":[
                    {"decision":"accept","label":"Approve"},
                    {"decision":"acceptForSession","label":"Approve for this session"},
                    {"decision":"decline","label":"Decline"}
                ]}),
            )
        };
        let request = orchestration_runtime::begin(
            projection.state,
            projection.thread,
            &projection.turn.run,
            request_kind,
            &data,
            &json!(id),
        )?;
        self.requests
            .insert(request, (kind.to_owned(), native.clone()));
        Ok(())
    }

    async fn respond(
        &mut self,
        projection: &Projection<'_>,
        host: &Host,
        session: &str,
        control: Control,
    ) -> Result<(), String> {
        match control {
            Control::Reply { request_id, reply } => {
                let Some((kind, native)) = self.requests.remove(&request_id) else {
                    return Ok(());
                };
                let id = native["id"]
                    .as_str()
                    .ok_or("Invalid OpenCode request ID.")?;
                let request_session = native["sessionID"].as_str().unwrap_or(session);
                let declined = matches!(reply["decision"].as_str(), Some("decline" | "cancel"));
                match kind.as_str() {
                    "question.asked" => {
                        let path = if declined {
                            ["question", id, "reject"]
                        } else {
                            ["question", id, "reply"]
                        };
                        let answers: Vec<_> = native["questions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .map(|(i, _)| {
                                let answer = &reply["answers"][i.to_string()];
                                answer.as_array().cloned().unwrap_or_else(|| {
                                    answer
                                        .as_str()
                                        .map(|text| vec![json!(text)])
                                        .unwrap_or_default()
                                })
                            })
                            .collect();
                        host.call(
                            Method::POST,
                            &path,
                            (!declined).then(|| json!({"answers":answers})),
                        )
                        .await?;
                    }
                    "form.created" => {
                        let base = ["api", "session", request_session, "form", id];
                        if declined {
                            host.call(Method::DELETE, &base, None).await?;
                        } else {
                            let answer = form_answers(&native, &reply["answers"]);
                            host.call(
                                Method::POST,
                                &["api", "session", request_session, "form", id, "reply"],
                                Some(json!({"answer":answer})),
                            )
                            .await?;
                        }
                    }
                    _ => {
                        let decision = match reply["decision"].as_str() {
                            Some("accept") => "once",
                            Some("acceptForSession" | "acceptAlways") => "always",
                            _ => "reject",
                        };
                        if host.v2 {
                            if decision == "always" {
                                if let Some(rules) = self.permissions.as_array_mut() {
                                    for resource in native["save"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str)
                                    {
                                        let grant = json!({"action":native["action"],"resource":resource,"effect":"allow"});
                                        if !rules.contains(&grant) {
                                            rules.push(grant);
                                        }
                                    }
                                }
                                host.call(
                                    Method::PATCH,
                                    &["api", "session", session],
                                    Some(json!({"permissions":self.permissions})),
                                )
                                .await?;
                            }
                            let response = if decision == "always" {
                                "once"
                            } else {
                                decision
                            };
                            host.call(
                                Method::POST,
                                &["api", "session", request_session, "permission", id, "reply"],
                                Some(json!({"decision":response})),
                            )
                            .await?;
                        } else {
                            host.call(
                                Method::POST,
                                &["permission", id, "reply"],
                                Some(json!({"reply":decision})),
                            )
                            .await?;
                        }
                    }
                }
            }
            Control::StopTask { confirmed, .. } => {
                let _ = confirmed.send(false);
            }
            Control::Steer { message, item_id } => {
                let accepted = if host.v2 {
                    if let Some(text) = message["text"].as_str() {
                        host.call(Method::POST,&["api","session",session,"prompt"],
                            Some(json!({"id":message_id(),"text":text,"delivery":"steer","resume":false})))
                            .await.is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                };
                orchestration_runtime::finish_steer(
                    projection.state,
                    projection.thread,
                    &item_id,
                    accepted,
                );
            }
        }
        Ok(())
    }
}

fn tool_output(output: &Value) -> String {
    if let Some(text) = output.as_str() {
        return text.to_owned();
    }
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn form_questions(form: &Value) -> Option<Vec<Value>> {
    form["fields"].as_array()?.iter().enumerate().map(|(index,field)| {
        let kind=field["type"].as_str()?;
        if !matches!(kind,"string"|"multiselect") || field["hidden"]==true
            || field["when"].as_array().is_some_and(|when|!when.is_empty()) {
            return None;
        }
        let title=format!("Question {}",index+1);
        let header=field["title"].as_str().filter(|title|!title.trim().is_empty()).unwrap_or(&title);
        let options: Vec<_>=field["options"].as_array().into_iter().flatten().filter_map(|option|{
            let value=option["value"].as_str()?;
            let label=option["label"].as_str().filter(|label|!label.trim().is_empty()).unwrap_or(value);
            Some(json!({"label":label,"description":option["description"].as_str().unwrap_or(label),"value":value}))
        }).collect();
        Some(json!({"id":field["key"].as_str()?,"header":header,"question":field["description"].as_str().unwrap_or(header),
            "options":options,"multiSelect":kind=="multiselect","isOther":field["custom"]==true || options.is_empty()}))
    }).collect()
}

fn form_answers(form: &Value, answers: &Value) -> Value {
    form["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|field| {
            let key = field["key"].as_str()?;
            let answer = &answers[key];
            let values: Vec<_> = answer
                .as_array()
                .map(|values| values.iter().filter_map(Value::as_str).collect())
                .unwrap_or_else(|| answer.as_str().into_iter().collect());
            if values.is_empty() {
                return None;
            }
            let value = if field["type"] == "multiselect" {
                json!(values)
            } else {
                json!(values.join(", "))
            };
            Some((key.to_owned(), value))
        })
        .collect::<serde_json::Map<String, Value>>()
        .into()
}

fn open_code_error(error: &Value) -> String {
    let marker =
        format!("{} {} {}", error["name"], error["type"], error["message"]).to_ascii_lowercase();
    if ["quota", "ratelimit", "rate limit", "usage limit", "429"]
        .iter()
        .any(|text| marker.contains(text))
    {
        "OpenCode usage limit reached.".into()
    } else {
        "OpenCode turn failed.".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_recorded_form_keeps_native_question_keys() {
        let tape=include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/opencode2_question/opencode_transcript.ndjson");
        let frame = tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|row| {
                let event = &row["frame"]["event"];
                (event["type"] == "form.created").then(|| event["data"]["form"].clone())
            })
            .unwrap();
        let questions = form_questions(&frame).unwrap();
        assert_eq!(questions[0]["id"], frame["fields"][0]["key"]);
        let key = questions[0]["id"].as_str().unwrap();
        if let Some(value) = questions[0]["options"][0]["value"].as_str() {
            let answers = form_answers(&frame, &json!({key:[value]}));
            assert!(!answers[key].is_null());
        }
    }

    #[test]
    fn splits_complete_events_with_mixed_line_endings() {
        let bytes = b"data: {}\r\n\r\ndata: {}\n\n";
        assert_eq!(boundary(bytes), Some((8, 4)));
        assert_eq!(boundary(&bytes[..11]), None);
    }

    #[test]
    fn permission_rules_deny_disabled_skills_for_v1_and_v2() {
        let disabled = vec!["grill-me".to_owned(), "deploy".to_owned()];
        let v2 = permission_rules("full-access", true, false, &disabled);
        let v2_rows = v2.as_array().unwrap();
        assert!(v2_rows.contains(&json!({"action":"skill","resource":"grill-me","effect":"deny"})));
        assert!(v2_rows.contains(&json!({"action":"skill","resource":"deploy","effect":"deny"})));
        let v1 = permission_rules("auto", false, false, &disabled);
        let v1_rows = v1.as_array().unwrap();
        assert!(
            v1_rows.contains(&json!({"permission":"skill","pattern":"grill-me","action":"deny"}))
        );
        assert!(v1_rows.contains(&json!({"permission":"skill","pattern":"deploy","action":"deny"})));
    }
}
