use super::{process, projection::Projection, InstanceConfig};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

fn worker() -> Option<(PathBuf, Vec<String>)> {
    let own = std::env::current_exe().ok();
    let explicit = std::env::var_os("RS3CODE_SERVER_ENTRY").map(PathBuf::from);
    let paths = explicit
        .into_iter()
        .chain(
            own.as_deref()
                .into_iter()
                .flat_map(|path| path.ancestors().skip(1).take(4))
                .flat_map(|dir| {
                    [
                        dir.join("bin.mjs"),
                        dir.join("server/dist/bin.mjs"),
                        dir.join("resources/server/dist/bin.mjs"),
                    ]
                }),
        )
        .chain([PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/server/dist/bin.mjs")]);
    for entry in paths {
        if entry.is_file() {
            let node = std::env::var_os("RS3CODE_NODE_PATH")
                .map(PathBuf::from)
                .filter(|path| path.is_file())
                .or_else(|| process::which("node"));
            if let Some(node) = node {
                return Some((
                    node,
                    vec![
                        entry.to_string_lossy().into_owned(),
                        "__cursor-sdk-worker".into(),
                    ],
                ));
            }
        }
    }
    process::which("t3")
        .or_else(|| process::which("t3code"))
        .filter(|worker| own.as_ref().is_none_or(|own| worker != own))
        .map(|worker| (worker, vec!["__cursor-sdk-worker".into()]))
}

pub(super) async fn run(
    config: &InstanceConfig,
    projection: &mut Projection<'_>,
    controls: &mut mpsc::Receiver<crate::codex_session::Control>,
) -> Result<(String, String), String> {
    let turn = projection.turn;
    let (binary, args) = worker()
        .ok_or("The Grok Build SDK worker is unavailable. Build or install the T3 Code CLI.")?;
    let mut command = process::command_for(&binary.to_string_lossy());
    command
        .args(&args)
        .current_dir(&turn.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, _tree) = process::spawn_turn(&mut command)?;
    let mut input = child.stdin.take().ok_or("Grok Build SDK stdin missing.")?;
    let mut output = BufReader::new(
        child
            .stdout
            .take()
            .ok_or("Grok Build SDK stdout missing.")?,
    )
    .lines();
    let auto_review = matches!(turn.runtime_mode.as_str(), "approval-required" | "auto");
    let sandbox = turn.runtime_mode != "full-access" && !(cfg!(windows) && auto_review);
    let sources = if turn.runtime_mode == "full-access" {
        vec!["user", "team", "mdm", "plugins", "project"]
    } else {
        vec!["user", "team", "mdm", "plugins"]
    };
    let mut options = json!({
        "name":format!("T3 Code {}",projection.thread),
        "mode":if turn.interaction_mode=="plan"{"plan"}else{"agent"},
        "model":{"id":turn.model.as_deref().filter(|model| !matches!(*model,"auto"|"default")).unwrap_or("default")},
        "local":{"cwd":turn.cwd,"autoReview":auto_review,"sandboxOptions":{"enabled":sandbox},
            "settingSources":sources,"enableAgentRetries":true}
    });
    if let Some(api_key) = super::probe::cursor_api_key(config) {
        options["apiKey"] = json!(api_key);
    }
    let servers = crate::mcp_gateway::provider_servers(
        projection.state,
        projection.thread,
        &format!("session:rs3:{}", turn.run),
    );
    let servers: serde_json::Map<String, Value> = servers
        .into_iter()
        .filter_map(|server| {
            let name = server["name"].as_str()?.to_owned();
            let headers: serde_json::Map<String, Value> = server["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|header| {
                    Some((header["name"].as_str()?.to_owned(), header["value"].clone()))
                })
                .collect();
            Some((
                name,
                json!({"type":"http","url":server["url"],"headers":headers}),
            ))
        })
        .collect();
    let mut send_options = json!({"model": options["model"],"mode":options["mode"]});
    if !servers.is_empty() {
        send_options["mcpServers"] = json!(servers);
    }
    send(&mut input,json!({
        "id":1,"type":"open","operation":if turn.native.is_some(){"resume"}else{"create"},
        "agentId":turn.native,"storeCwd":turn.cwd,"options":options,"threadId":projection.thread,
        "providerSessionId":format!("session:rs3:{}",turn.run)
    })).await?;
    let agent = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let frame = read(&mut output).await?;
            if frame["type"] == "response" && frame["id"] == 1 {
                if frame["ok"] != true {
                    return Err(error(&frame["error"]));
                }
                return frame["result"]["agentId"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("Grok Build SDK returned no agent ID.".into());
            }
        }
    })
    .await
    .map_err(|_| "Grok Build SDK could not open the agent in time.")??;
    projection.set_native(&agent);
    send(
        &mut input,
        json!({"id":2,"type":"send","sessionId":1,"message":turn.text,"options":send_options}),
    )
    .await?;
    let mut next = 3;
    let mut stream = Turn::default();
    let answer = tokio::time::timeout(Duration::from_secs(600),async {
        loop {
            let frame = tokio::select! {
                frame=read(&mut output)=>frame?,
                Some(control)=controls.recv()=>{
                    match control {
                        crate::codex_session::Control::StopTask { task_id,confirmed }=>{
                            send(&mut input,json!({"id":next,"type":"stopBackgroundShell","sessionId":1,"shellId":task_id})).await?;
                            stream.stop.insert(next,confirmed);
                            next+=1;
                        }
                        crate::codex_session::Control::Steer { message, item_id }=>{
                            if let Some(text)=message["text"].as_str() {
                                send(&mut input,json!({"id":next,"type":"steer","sendId":2,"text":text})).await?;
                                stream.steer.insert(next,item_id);
                                next+=1;
                            }
                        }
                        crate::codex_session::Control::Reply { .. }=>{}
                    }
                    continue;
                }
            };
            match frame["type"].as_str() {
                Some("delta") if frame["sendId"]==2 => stream.update(projection,&frame["update"])?,
                Some("runDone") if frame["sendId"]==2 => {
                    let result=&frame["result"];
                    if frame["ok"]==true && result["status"]=="finished" { return Ok(std::mem::take(&mut stream.answer)); }
                    return Err(error(frame.get("error").unwrap_or(&result["error"])));
                }
                Some("response") if frame["id"]==2 && frame["ok"]==false => return Err(error(&frame["error"])),
                Some("response") => {
                    if let Some(id)=frame["id"].as_u64() {
                        if let Some(confirmed)=stream.stop.remove(&id) { let _=confirmed.send(frame["ok"]==true && frame["result"]==true); }
                        if let Some(steer)=stream.steer.remove(&id) {
                            crate::orchestration_runtime::finish_steer(projection.state,projection.thread,&steer,frame["ok"]==true);
                        }
                    }
                }
                _=>{}
            }
        }
    }).await.map_err(|_| "Grok Build turn timed out.")??;
    send(&mut input, json!({"id":next,"type":"close"})).await?;
    drop(input);
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    Ok((agent, answer))
}

async fn send(input: &mut tokio::process::ChildStdin, frame: Value) -> Result<(), String> {
    process::write_line(input, &frame.to_string())
        .await
        .map_err(|_| "Could not write to the Grok Build SDK.".into())
}

async fn read(
    output: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) -> Result<Value, String> {
    loop {
        let line = output
            .next_line()
            .await
            .map_err(|_| "Could not read the Grok Build SDK.")?
            .ok_or("Grok Build SDK exited before completing the request.")?;
        if let Ok(frame) = serde_json::from_str::<Value>(&line) {
            return Ok(frame);
        }
    }
}

fn error(value: &Value) -> String {
    let cause = value.get("cause").unwrap_or(value);
    let kind = cause["sdkErrorKind"]
        .as_str()
        .or_else(|| cause["name"].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if cause["status"] == 429 || kind.contains("rate") || kind.contains("quota") {
        "Grok Build usage limit reached.".into()
    } else {
        "Grok Build SDK request failed.".into()
    }
}

#[derive(Default)]
struct Turn {
    answer: String,
    thought: String,
    stop: HashMap<u64, tokio::sync::oneshot::Sender<bool>>,
    steer: HashMap<u64, String>,
}

impl Turn {
    fn update(&mut self, projection: &mut Projection<'_>, update: &Value) -> Result<(), String> {
        match update["type"].as_str() {
            Some("text-delta") => {
                self.answer
                    .push_str(update["text"].as_str().unwrap_or_default());
                projection.assistant(&self.answer)
            }
            Some("thinking-delta") => {
                self.thought
                    .push_str(update["text"].as_str().unwrap_or_default());
                projection.item(
                    "thought",
                    "running",
                    json!({"type":"reasoning","text":self.thought}),
                )
            }
            Some("thinking-completed") => projection.item(
                "thought",
                "completed",
                json!({"type":"reasoning","text":self.thought}),
            ),
            Some("tool-call-started" | "partial-tool-call" | "tool-call-completed") => {
                let Some(id) = update["callId"].as_str() else {
                    return Ok(());
                };
                let tool = &update["toolCall"];
                let name = tool["type"].as_str();
                let result = &tool["result"];
                let status = if update["type"] != "tool-call-completed" {
                    "running"
                } else if result["status"] == "error" || result["permissionDenied"].is_object() {
                    "failed"
                } else {
                    "completed"
                };
                let data = if name == Some("shell") {
                    let output = ["stdout", "stderr"]
                        .into_iter()
                        .filter_map(|key| result["value"][key].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    json!({"type":"command_execution","title":name,"input":tool["args"]["command"].as_str().unwrap_or_default(),"output":output})
                } else {
                    json!({"type":"dynamic_tool","title":name,"toolName":name,"input":tool["args"],"output":result})
                };
                projection.item(&format!("tool:{id}"), status, data)
            }
            _ => Ok(()),
        }
    }
}

pub(super) async fn usage(config: &InstanceConfig, checked: &str) -> Value {
    let available = read_usage(config, checked).await;
    available.unwrap_or_else(||json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":"probeFailed","message":"Grok Build could not read usage limits."}}))
}

async fn read_usage(config: &InstanceConfig, checked: &str) -> Option<Value> {
    const DEFAULT_ENDPOINT: &str = "https://api2.cursor.sh";
    let endpoint = config
        .string("apiEndpoint")
        .or_else(|| std::env::var("CURSOR_API_ENDPOINT").ok())
        .unwrap_or(DEFAULT_ENDPOINT.into());
    let endpoint = endpoint.trim_end_matches('/');
    let client = super::http_client();
    let token = match std::env::var("CURSOR_AUTH_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
    {
        Some(token) => token,
        None if endpoint == DEFAULT_ENDPOINT => {
            let api_key = super::probe::cursor_api_key(config)?;
            let response: Value = client
                .post(format!("{DEFAULT_ENDPOINT}/auth/exchange_user_api_key"))
                .bearer_auth(api_key)
                .json(&json!({}))
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?
                .json()
                .await
                .ok()?;
            response["accessToken"].as_str()?.to_owned()
        }
        None => {
            return Some(
                json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":"unsupported"}}),
            )
        }
    };
    let data: Value = client
        .post(format!(
            "{endpoint}/aiserver.v1.DashboardService/GetCurrentPeriodUsage"
        ))
        .bearer_auth(token)
        .header("connect-protocol-version", "1")
        .header("x-cursor-client-type", "cli")
        .json(&json!({}))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    let number = |key: &str| {
        data[key]
            .as_i64()
            .or_else(|| data[key].as_str()?.parse().ok())
    };
    let end = number("billingCycleEnd").filter(|millis| *millis > 0);
    let duration = end
        .zip(number("billingCycleStart").filter(|millis| *millis > 0))
        .map(|(end, start)| (end - start + 30_000) / 60_000)
        .filter(|minutes| *minutes > 0);
    let windows: Vec<_> = [
        ("totalPercentUsed", "Overall"),
        ("autoPercentUsed", "Cursor Models"),
        ("apiPercentUsed", "API Models"),
    ]
    .into_iter()
    .filter_map(|(id, label)| {
        let used = data["planUsage"][id].as_f64()?;
        let mut window =
            json!({"id":id,"kind":"monthly","label":label,"usedPercent":used.clamp(0.0,100.0)});
        if let Some(end) = end {
            window["resetsAt"] = json!(crate::auth::iso(end));
        }
        if let Some(duration) = duration {
            window["windowDurationMins"] = json!(duration);
        }
        Some(window)
    })
    .collect();
    if windows.is_empty() {
        Some(json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":"unsupported"}}))
    } else {
        Some(json!({"checkedAt":checked,"windows":windows}))
    }
}
