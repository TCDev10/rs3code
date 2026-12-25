use super::{process, projection::Projection, InstanceConfig};
use crate::codex_session::Control;
use crate::orchestration_runtime;
use reqwest::{Client, Method, Response, Url};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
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
            request.header("x-opencode-directory", &self.cwd)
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
            if self.call(Method::GET, &["api", "info"], None).await.is_ok() {
                return Ok(());
            }
            self.v2 = false;
            if self
                .call(Method::GET, &["global", "health"], None)
                .await
                .is_ok()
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

pub(super) async fn run(
    config: &InstanceConfig,
    projection: &mut Projection<'_>,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<(String, String), String> {
    let turn = projection.turn;
    let mut child = None;
    let password;
    let (base, local) = if let Some(url) = config.string("serverUrl") {
        password = config.string("serverPassword");
        (url, false)
    } else {
        let port = process::free_port()?;
        password = Some(uuid::Uuid::new_v4().simple().to_string());
        child = Some(
            process::command_for(&config.binary("opencode"))
                .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")])
                .env(
                    "OPENCODE_SERVER_PASSWORD",
                    password.as_deref().unwrap_or_default(),
                )
                .current_dir(&turn.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| "Could not launch OpenCode.")?,
        );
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
        cwd: turn.cwd.clone(),
        password,
        v2: false,
    };
    host.connect(local).await?;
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
            json!({"permissions":rules,"location":{"directory":directory},"model":model})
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
    let prompt = if host.v2 {
        json!({"id":format!("msg_t3_{}",uuid::Uuid::new_v4().simple()),"text":turn.text,"delivery":null,"resume":null})
    } else {
        let mut prompt = json!({"parts":[{"type":"text","text":turn.text}]});
        if let Some(model) = model {
            prompt["model"] = model;
        }
        prompt
    };
    host.call(Method::POST, &path, Some(prompt)).await?;
    let mut stream = Turn::default();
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
    if let Some(mut child) = child.take() {
        let _ = child.kill().await;
    }
    Ok((session, result?))
}

fn permission_rules(mode: &str, v2: bool, plan: bool) -> Value {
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
                    self.respond(host,session,control).await?;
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
            if scope != Some(session) {
                continue;
            }
            match kind {
                "message.part.updated" => {
                    let part = &data["part"];
                    if let Some(id) = part["id"].as_str() {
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
                "session.idle" | "session.execution.succeeded" => {
                    return Ok(std::mem::take(&mut self.answer))
                }
                "session.status" if data["status"]["type"] == "idle" => {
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
                let item = if name == Some("bash") || name == Some("shell") {
                    json!({"type":"command_execution","title":name,"input":state["input"]["command"].as_str().unwrap_or_default(),
                        "output":state["output"].as_str().unwrap_or_default()})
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
                super::acp_live::form_questions(&native["schema"]).unwrap_or_default()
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
                        let base = ["api", "session", session, "form", id];
                        if declined {
                            host.call(Method::DELETE, &base, None).await?;
                        } else {
                            let answer =
                                super::acp_live::form_answers(&native["schema"], &reply["answers"])
                                    .ok_or("Invalid OpenCode form answers.")?;
                            host.call(
                                Method::POST,
                                &["api", "session", session, "form", id, "reply"],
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
                            host.call(
                                Method::POST,
                                &["api", "session", session, "permission", id, "reply"],
                                Some(json!({"decision":decision})),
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
            Control::Steer { .. } => {}
        }
        Ok(())
    }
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
