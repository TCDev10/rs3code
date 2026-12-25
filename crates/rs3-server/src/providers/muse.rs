use super::{process, projection::Projection, InstanceConfig};
use crate::codex_session::Control;
use crate::orchestration_runtime;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;

struct Host {
    child: Child,
    _tree: crate::threads::TurnProcessTree,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    session: String,
    queued: VecDeque<Value>,
}

impl Host {
    fn launch(config: &InstanceConfig, projection: &Projection<'_>) -> Result<Self, String> {
        let turn = projection.turn;
        let mut command = process::command_for(&config.binary("muse"));
        command.args(["serve", "--trust-workspace"]);
        if turn.runtime_mode == "full-access" {
            command.arg("--disable-sandbox");
        }
        command
            .env_remove("META_API_KEY")
            .env("MUSE_NO_AUTO_UPDATE", "1")
            .current_dir(&turn.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (mut child, tree) = process::spawn_turn(&mut command)?;
        Ok(Self {
            output: BufReader::new(child.stdout.take().ok_or("Muse stdout unavailable.")?).lines(),
            input: child.stdin.take().ok_or("Muse stdin unavailable.")?,
            child,
            _tree: tree,
            next_id: 0,
            session: String::new(),
            queued: VecDeque::new(),
        })
    }

    async fn write(&mut self, frame: Value) -> Result<(), String> {
        process::write_line(&mut self.input, &frame.to_string()).await
    }

    async fn read(&mut self) -> Result<Value, String> {
        loop {
            let line = self
                .output
                .next_line()
                .await
                .map_err(|_| "Could not read the Muse stream.")?
                .ok_or("Muse exited before completing the request.")?;
            if line.trim().is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(&line).map_err(|_| "Invalid Muse frame.")?;
            if frame["jsonrpc"] != "2.0" {
                return Err("Invalid Muse JSON-RPC envelope.".into());
            }
            if let Some(method) = frame["method"].as_str().filter(|_| !frame["id"].is_null()) {
                let frame = if matches!(method, "approval/request" | "userInput/request") {
                    json!({"jsonrpc":"2.0","id":frame["id"],"result":{}})
                } else {
                    json!({"jsonrpc":"2.0","id":frame["id"],"error":{"code":-32601,"message":"Unsupported Muse request"}})
                };
                self.write(frame).await?;
            } else {
                return Ok(frame);
            }
        }
    }

    async fn call(
        &mut self,
        method: &str,
        mut params: Value,
        command: Option<&str>,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        if !self.session.is_empty() {
            params["sessionId"] = json!(self.session);
        }
        if let Some(command) = command {
            params["commandId"] = json!(command);
        }
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let frame = self.read().await?;
                if frame["method"].is_string() {
                    self.queued.push_back(frame);
                } else if frame["id"] == id {
                    if frame["error"].is_object() {
                        return Err(format!("Muse {method} failed."));
                    }
                    let result = frame["result"].clone();
                    if command
                        .zip(result.get("commandId"))
                        .is_some_and(|(command, echo)| echo != command)
                    {
                        return Err("Muse returned an unrelated command response.".into());
                    }
                    return Ok(result);
                } else {
                    return Err("Muse returned an unrelated request response.".into());
                }
            }
        })
        .await
        .map_err(|_| format!("Muse {method} timed out."))?
    }
}

pub(super) async fn run(
    config: &InstanceConfig,
    projection: &mut Projection<'_>,
    controls: &mut mpsc::Receiver<Control>,
) -> Result<(String, String), String> {
    let turn = projection.turn;
    let mut host = Host::launch(config, projection)?;
    let init = host
        .call(
            "initialize",
            json!({
                "clientInfo":{"name":"t3_code","title":"T3 Code","version":"1"},
                "capabilities":{"requestedCapabilities":["sessionMcp"]}
            }),
            None,
        )
        .await?;
    if init["schema"]["version"] != 1 {
        return Err("Muse uses an unsupported protocol version.".into());
    }
    host.write(json!({"jsonrpc":"2.0","method":"initialized"}))
        .await?;
    let session_cmd = uuid::Uuid::now_v7().to_string();
    host.session = turn.native.clone().unwrap_or_else(|| session_cmd.clone());
    let approval_mode = if turn.runtime_mode == "full-access" {
        "allowAll"
    } else {
        "promptUnmatched"
    };
    let profile = match turn.runtime_mode.as_str() {
        "full-access" => ":unrestricted",
        "auto" => ":auto-review",
        _ => ":ask-me",
    };
    let mut params = if turn.native.is_some() {
        json!({"excludeItems":true,"permissionProfile":profile})
    } else {
        json!({"workspaceRoot":turn.cwd,"providerId":"meta","approvalMode":approval_mode,"permissionProfile":profile})
    };
    if turn.native.is_none() {
        if let Some(model) = turn
            .model
            .as_deref()
            .filter(|model| !model.eq_ignore_ascii_case("default"))
        {
            params["modelId"] = json!(model);
        }
    }
    if init["grantedCapabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|cap| cap == "sessionMcp")
    {
        let servers = crate::mcp_gateway::provider_servers(
            projection.state,
            projection.thread,
            &format!("session:rs3:{}", turn.run),
        );
        let config: serde_json::Map<String, Value> = servers.into_iter().filter_map(|server| {
            let name = server["name"].as_str()?.to_owned();
            let headers = server["headers"].as_array().into_iter().flatten().filter_map(|header| {
                Some((header["name"].as_str()?.to_owned(),header["value"].clone()))
            }).collect::<serde_json::Map<String, Value>>();
            Some((name,json!({"transport":"streamableHttp","mode":"optional","url":server["url"],"headers":headers})))
        }).collect();
        if !config.is_empty() {
            params["config"] = json!({"mcpServers":config});
        }
    }
    let method = if turn.native.is_some() {
        "session/resume"
    } else {
        "session/start"
    };
    let result = host.call(method, params, Some(&session_cmd)).await?;
    if result["session"]["sessionId"] != host.session {
        return Err("Muse returned an unrelated session.".into());
    }
    if turn.native.is_some() {
        host.call(
            "session/setApprovalMode",
            json!({"mode":approval_mode}),
            Some(&uuid::Uuid::now_v7().to_string()),
        )
        .await?;
    }
    projection.set_native(&host.session);
    let native_turn = uuid::Uuid::now_v7().to_string();
    let mut prompt = json!({
        "input":[{"type":"text","text":turn.text}],"displayText":turn.text,
        "workspaceRoots":[turn.cwd],"ifBusy":"queue"
    });
    if let Some(effort) = turn.effort.as_deref() {
        prompt["reasoningEffort"] = json!(effort);
    }
    let admitted = host.call("turn/start", prompt, Some(&native_turn)).await?;
    if admitted["turnId"] != native_turn {
        return Err("Muse returned an unrelated turn.".into());
    }
    projection.set_native_turn(&native_turn)?;
    let mut stream = Turn::default();
    let text = tokio::time::timeout(
        Duration::from_secs(600),
        stream.collect(projection, &mut host, &native_turn, controls),
    )
    .await
    .map_err(|_| "Muse turn timed out.".to_owned())??;
    let session = host.session;
    drop(host.input);
    if tokio::time::timeout(Duration::from_secs(2), host.child.wait())
        .await
        .is_err()
    {
        let _ = host.child.kill().await;
    }
    Ok((session, text))
}

#[derive(Default)]
struct Turn {
    items: HashMap<String, Value>,
    order: Vec<String>,
    requests: HashMap<String, Value>,
}

impl Turn {
    async fn collect(
        &mut self,
        projection: &mut Projection<'_>,
        host: &mut Host,
        turn_id: &str,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<String, String> {
        loop {
            let frame = if let Some(frame) = host.queued.pop_front() {
                frame
            } else {
                tokio::select! {
                    frame = host.read() => frame?,
                    Some(control) = controls.recv() => {
                        self.respond(projection, host, turn_id, control).await?;
                        continue;
                    }
                }
            };
            let params = &frame["params"];
            if params["sessionId"]
                .as_str()
                .is_some_and(|id| id != host.session)
                || params["turnId"].as_str().is_some_and(|id| id != turn_id)
            {
                continue;
            }
            match frame["method"].as_str() {
                Some("item/started" | "item/updated" | "item/completed") => {
                    let item = &params["item"];
                    if let Some(id) = item["itemId"].as_str() {
                        if item["turnId"].as_str().is_some_and(|id| id != turn_id) {
                            continue;
                        }
                        if let Some(previous) = self.items.get(id) {
                            if item["revision"].as_u64() <= previous["revision"].as_u64() {
                                continue;
                            }
                        } else {
                            self.order.push(id.to_owned());
                        }
                        self.items.insert(id.to_owned(), item.clone());
                        self.project(projection, id)?;
                    }
                }
                Some("item/delta") => {
                    if let (Some(id), Some(delta)) =
                        (params["itemId"].as_str(), params["delta"].as_str())
                    {
                        if let Some(item) = self
                            .items
                            .get_mut(id)
                            .filter(|item| item["status"] == "inProgress")
                        {
                            let key = match params["field"].as_str() {
                                None | Some("text") => "text",
                                Some("output" | "visibleOutput") => "visibleOutput",
                                Some(field) if field.starts_with("summary.") => {
                                    let Some(index) = field[8..]
                                        .parse::<usize>()
                                        .ok()
                                        .filter(|index| *index < 100)
                                    else {
                                        continue;
                                    };
                                    let mut summary =
                                        item["summary"].as_array().cloned().unwrap_or_default();
                                    if summary.len() <= index {
                                        summary.resize_with(index + 1, || json!(""));
                                    }
                                    let current = summary[index].as_str().unwrap_or_default();
                                    summary[index] = json!(format!("{current}{delta}"));
                                    item["summary"] = json!(summary);
                                    self.project(projection, id)?;
                                    continue;
                                }
                                _ => continue,
                            };
                            let mut value = item[key].as_str().unwrap_or_default().to_owned();
                            value.push_str(delta);
                            item[key] = json!(value);
                            self.project(projection, id)?;
                        }
                    }
                }
                Some("approval/requested" | "approval/updated") => {
                    self.approval(projection, params)?
                }
                Some("userInput/requested") => {
                    if let Some(id) = params["userInputId"].as_str() {
                        if self
                            .requests
                            .values()
                            .any(|request| request["userInputId"] == id)
                        {
                            continue;
                        }
                        let id = json!(format!("question:{id}"));
                        let mut data = params.clone();
                        if let Some(questions) = data["questions"].as_array_mut() {
                            for question in questions {
                                question["isOther"] = json!(true);
                                question["required"] = json!(true);
                                for field in ["minSelections", "maxSelections"] {
                                    if let Some(value) = question["selection"].get(field).cloned() {
                                        question[field] = value;
                                    }
                                }
                            }
                        }
                        let request = orchestration_runtime::begin(
                            projection.state,
                            projection.thread,
                            &projection.turn.run,
                            "user_input",
                            &data,
                            &id,
                        )?;
                        self.requests.insert(request, params.clone());
                    }
                }
                Some("approval/resolved" | "userInput/settled") => {
                    let key = if frame["method"] == "approval/resolved" {
                        "approvalId"
                    } else {
                        "userInputId"
                    };
                    if let Some(request) = params[key].as_str().and_then(|native| {
                        self.requests
                            .iter()
                            .find(|(_, value)| value[key] == native)
                            .map(|(id, _)| id.clone())
                    }) {
                        self.requests.remove(&request);
                        let accepted = !matches!(
                            params["decision"].as_str(),
                            Some("denied" | "abort" | "deniedPolicyAmendment")
                        ) && params["status"] != "cancelled";
                        orchestration_runtime::provider_closed_request(
                            projection.state,
                            projection.thread,
                            &request,
                            accepted,
                        )?;
                    }
                }
                Some("turn/completed") if params["turnId"] == turn_id => {
                    if params["terminal"] == "completed" {
                        return Ok(self.answer());
                    }
                    if params.pointer("/error/quota").is_some() {
                        return Err("Muse usage limit reached.".into());
                    }
                    return Err("Muse turn did not complete.".into());
                }
                _ => {}
            }
        }
    }

    fn answer(&self) -> String {
        self.order
            .iter()
            .filter_map(|id| self.items.get(id))
            .filter(|item| item["kind"] == "agentMessage")
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn project(&self, projection: &mut Projection<'_>, id: &str) -> Result<(), String> {
        let item = &self.items[id];
        let status = match item["status"].as_str() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("cancelled") => "cancelled",
            _ => "running",
        };
        let title = item["tool"]
            .as_str()
            .filter(|value| !value.trim().is_empty());
        let data = match item["kind"].as_str() {
            Some("subagent") => {
                return projection.subagent(
                    id,
                    status,
                    item["role"].as_str(),
                    item["objective"].as_str().unwrap_or_default(),
                    item["result"]["text"]
                        .as_str()
                        .or_else(|| item["result"]["summary"].as_str())
                        .or_else(|| item["finalSummary"].as_str()),
                )
            }
            Some("agentMessage") => return projection.assistant(&self.answer()),
            Some("reasoning") => {
                json!({"type":"reasoning","text":item["text"].as_str().unwrap_or_default()})
            }
            Some("toolCall") if item["commandText"].is_string() => json!({
                "type":"command_execution","title":title,"input":item["commandText"],"output":item["visibleOutput"].as_str().unwrap_or_default()
            }),
            Some("toolCall") => {
                json!({"type":"dynamic_tool","title":title,"toolName":title,"input":item["args"],"output":item["visibleOutput"]})
            }
            _ => return Ok(()),
        };
        projection.item(&format!("item:{id}"), status, data)
    }

    fn approval(&mut self, projection: &Projection<'_>, params: &Value) -> Result<(), String> {
        let Some(id) = params["approvalId"].as_str() else {
            return Ok(());
        };
        let options: Vec<_> = params["availableChoices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|choice| {
                Some(json!({"decision":decision(choice)?,"label":choice["label"].as_str()?}))
            })
            .collect();
        let launch = &params["subject"];
        let kind = if launch["command"].is_string() {
            "command"
        } else if launch["path"].is_string() {
            if launch["access"] == "read" {
                "file-read"
            } else {
                "file-change"
            }
        } else {
            "permission"
        };
        if let Some((request, existing)) = self
            .requests
            .iter_mut()
            .find(|(_, request)| request["approvalId"] == id)
        {
            orchestration_runtime::revise_approval(
                projection.state,
                projection.thread,
                request,
                &json!({"options":options,"prompt":launch["command"]}),
            )?;
            *existing = params.clone();
            return Ok(());
        }
        let request = orchestration_runtime::begin(
            projection.state,
            projection.thread,
            &projection.turn.run,
            kind,
            &json!({"options":options,"command":launch["command"],"message":params["toolName"]}),
            &json!(format!("approval:{id}")),
        )?;
        self.requests.insert(request, params.clone());
        Ok(())
    }

    async fn respond(
        &mut self,
        projection: &Projection<'_>,
        host: &mut Host,
        turn_id: &str,
        control: Control,
    ) -> Result<(), String> {
        match control {
            Control::Reply { request_id, reply } => {
                let Some(request) = self.requests.remove(&request_id) else {
                    return Ok(());
                };
                let cmd = uuid::Uuid::now_v7().to_string();
                if request["approvalId"].is_string() {
                    let selected = reply["decision"].as_str();
                    let choices = request["availableChoices"]
                        .as_array()
                        .ok_or("Missing Muse approval choices.")?;
                    let choice = choices
                        .iter()
                        .find(|choice| decision(choice) == selected)
                        .or_else(|| {
                            if selected == Some("decline") {
                                choices
                                    .iter()
                                    .find(|choice| decision(choice) == Some("cancel"))
                            } else {
                                None
                            }
                        })
                        .ok_or("Muse did not offer this approval decision.")?;
                    host.call("approval/decide", json!({"approvalId":request["approvalId"],
                        "requirementId":request["currentRequirementId"],"choiceId":choice["choiceId"]}), Some(&cmd)).await?;
                } else {
                    let answers: Vec<_> = request["questions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|question| {
                            let key = question["id"].as_str()?;
                            let raw = &reply["answers"][key];
                            let values: Vec<_> = raw
                                .as_array()
                                .map(|values| values.iter().filter_map(Value::as_str).collect())
                                .unwrap_or_else(|| raw.as_str().into_iter().collect());
                            let (selected, free): (Vec<_>, Vec<_>) =
                                values.into_iter().partition(|value| {
                                    question["options"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .any(|opt| opt["label"] == *value)
                                });
                            let mut answer = json!({"questionId":key});
                            if !selected.is_empty() {
                                if question["selection"]["mode"] == "multiple" {
                                    answer["selectedLabels"] = json!(selected);
                                } else {
                                    answer["selectedLabel"] = json!(selected[0]);
                                }
                            }
                            if !free.is_empty() {
                                answer[if selected.is_empty() {
                                    "freeText"
                                } else {
                                    "note"
                                }] = json!(free.join("\n"));
                            }
                            Some(answer)
                        })
                        .collect();
                    host.call(
                        "userInput/answer",
                        json!({"userInputId":request["userInputId"],"answers":answers}),
                        Some(&cmd),
                    )
                    .await?;
                }
            }
            Control::StopTask { confirmed, .. } => {
                let _ = confirmed.send(false);
            }
            Control::Steer { message, item_id } => {
                let accepted = if let Some(text) = message["text"].as_str() {
                    host.call(
                        "turn/steer",
                        json!({
                            "expectedTurnId":turn_id,"input":[{"type":"text","text":text}],
                        }),
                        None,
                    )
                    .await
                    .is_ok_and(|result| result["turnId"] == turn_id)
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

fn decision(choice: &Value) -> Option<&'static str> {
    match choice["decision"].as_str()? {
        "approved" => Some("accept"),
        "approvedForSession" => Some("acceptForSession"),
        "approvedPolicyAmendment" if choice["scope"] == "session" => Some("acceptForSession"),
        "approvedPolicyAmendment" if choice["scope"] == "localPersistent" => Some("acceptAlways"),
        "denied" | "deniedPolicyAmendment" => Some("decline"),
        "abort" => Some("cancel"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_muse_permission_retains_vendor_choice_and_requirement() {
        let tape=include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/muse_permission/muse_transcript.ndjson");
        let rows: Vec<_> = tape
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        let approval = rows
            .iter()
            .find(|row| row["frame"]["method"] == "approval/requested")
            .unwrap();
        let decision_frame = rows
            .iter()
            .find(|row| row["frame"]["method"] == "approval/decide")
            .unwrap();
        let payload = &approval["frame"]["params"];
        let chosen = &decision_frame["frame"]["params"];
        assert_eq!(chosen["requirementId"], payload["currentRequirementId"]);
        let choice = payload["availableChoices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|choice| choice["choiceId"] == chosen["choiceId"])
            .unwrap();
        assert!(decision(choice).is_some());
        let (state, home) = super::super::tests::test_state();
        let turn = super::super::tests::turn_fixture(&state, &home, "muse");
        let projection = Projection::new(&state, "provider-replay", &turn).unwrap();
        let mut stream = Turn::default();
        stream.approval(&projection, payload).unwrap();
        let projected = state.db.thread_projection("provider-replay").unwrap();
        assert_eq!(projected["runtimeRequests"][0]["status"], "pending");
        assert!(projected["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "approval_request"));
    }
}
