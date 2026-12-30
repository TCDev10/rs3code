//! Minimal ACP JSON-RPC client used by fx, Kiro, Antigravity and registry agents.

use super::process::{command_for, write_line};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, Lines};
use tokio::process::Child;
use tokio::time::timeout;

pub struct AcpClient {
    process: Option<(Child, crate::threads::TurnProcessTree)>,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    stdout: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    pub(super) config_options: Value,
    next_id: u64,
}

impl AcpClient {
    pub async fn spawn(bin: &str, args: &[&str], cwd: &Path) -> Result<Self, String> {
        Self::spawn_with_env(bin, args, cwd, None).await
    }

    pub(super) async fn spawn_with_env(
        bin: &str,
        args: &[&str],
        cwd: &Path,
        env: Option<super::ProcessEnv>,
    ) -> Result<Self, String> {
        let mut cmd = command_for(bin);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(env) = env {
            cmd.env_clear().envs(env);
        }
        let (mut child, tree) = super::process::spawn_turn(&mut cmd)?;
        let stdin = child.stdin.take().ok_or("ACP stdin missing")?;
        let stdout = child.stdout.take().ok_or("ACP stdout missing")?;
        Ok(Self {
            process: Some((child, tree)),
            stdin: Box::new(stdin),
            stdout: BufReader::new(Box::new(stdout) as Box<dyn AsyncRead + Send + Unpin>).lines(),
            config_options: Value::Null,
            next_id: 1,
        })
    }

    pub async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let id = self.send_request(method, params).await?;
        timeout(Duration::from_millis(timeout_ms), self.read_until_id(id))
            .await
            .map_err(|_| format!("ACP {method} timed out"))?
    }

    pub(super) async fn send_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    pub(super) async fn send(&mut self, frame: Value) -> Result<(), String> {
        write_line(&mut self.stdin, &frame.to_string()).await
    }

    pub(super) async fn next_frame(&mut self) -> Result<Value, String> {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .map_err(|_| "Could not read the ACP agent.")?
                .ok_or("The ACP agent closed stdout before responding.")?;
            if let Ok(frame) = serde_json::from_str::<Value>(line.trim()) {
                return Ok(frame);
            }
        }
    }

    pub(super) async fn reject_request(&mut self, frame: &Value) -> Result<(), String> {
        match frame["method"].as_str() {
            Some("session/request_permission") => self.send(json!({
                "jsonrpc":"2.0", "id":frame["id"], "result":{"outcome":{"outcome":"cancelled"}}
            })).await,
            Some("elicitation/create") => self.send(json!({
                "jsonrpc":"2.0", "id":frame["id"], "result":{"action":"decline"}
            })).await,
            Some(_) => self.send(json!({
                "jsonrpc":"2.0", "id":frame["id"], "error":{"code":-32601,"message":"Method not supported"}
            })).await,
            None => Ok(()),
        }
    }

    async fn read_until_id(&mut self, id: u64) -> Result<Value, String> {
        loop {
            let value = self.next_frame().await?;
            if value["method"].is_string() {
                if !value["id"].is_null() {
                    self.reject_request(&value).await?;
                } else if value
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some("config_option_update")
                {
                    self.config_options = value["params"]["update"]["configOptions"].clone();
                }
            } else if value["id"].as_u64() == Some(id) {
                let result = response(&value)?;
                if result["configOptions"].is_array() {
                    self.config_options = result["configOptions"].clone();
                }
                return Ok(result);
            }
        }
    }

    pub async fn prompt(
        &mut self,
        session_id: &str,
        text: &str,
        timeout_ms: u64,
        _recorder: Option<&super::turn::CommandRecorder>,
    ) -> Result<String, String> {
        let id = self
            .send_request("session/prompt", prompt_params(session_id, text))
            .await?;
        timeout(Duration::from_millis(timeout_ms), async {
            let mut reply = String::new();
            loop {
                let frame = self.next_frame().await?;
                if frame["method"] == "session/update" && frame["params"]["sessionId"] == session_id
                {
                    if let Some(text) = acp_update_text(&frame) {
                        reply.push_str(text);
                    }
                } else if frame["method"].is_string() && !frame["id"].is_null() {
                    self.reject_request(&frame).await?;
                } else if frame["id"] == id {
                    response(&frame)?;
                    return Ok(reply);
                }
            }
        })
        .await
        .map_err(|_| "ACP prompt timed out".to_string())?
    }

    pub async fn initialize(&mut self) -> Result<Value, String> {
        self.initialize_for(None).await
    }

    pub(super) async fn initialize_for(&mut self, driver: Option<&str>) -> Result<Value, String> {
        let mut capabilities = json!({
            "fs":{"readTextFile":false,"writeTextFile":false},
            "terminal":false,
        });
        if let Some(driver) = driver {
            capabilities["session"] = json!({"notices":{},"compaction":{}});
            capabilities["elicitation"] = if driver == "acpRegistry" {
                json!({"form":{},"url":{}})
            } else {
                json!({"form":{}})
            };
            if driver == "kiro" {
                capabilities["_meta"] = json!({"kiro":{"hooks":{"enabled":true,"v2":true}}});
            }
        }
        let info = json!({"name":"t3-code","version":env!("CARGO_PKG_VERSION")});
        self.request(
            "initialize",
            json!({
                "protocolVersion":1,"clientCapabilities":capabilities,"clientInfo":info,
                "capabilities":capabilities,"info":info,
            }),
            30_000,
        )
        .await
    }

    pub async fn shutdown(mut self) {
        if let Some((mut child, _tree)) = self.process.take() {
            let _ = child.kill().await;
        }
    }

    #[cfg(test)]
    pub(super) fn pair() -> (Self, tokio::io::DuplexStream) {
        let (client, peer) = tokio::io::duplex(32 * 1024);
        let (input, output) = tokio::io::split(client);
        (
            Self {
                process: None,
                stdin: Box::new(output),
                stdout: BufReader::new(Box::new(input) as Box<dyn AsyncRead + Send + Unpin>)
                    .lines(),
                config_options: Value::Null,
                next_id: 1,
            },
            peer,
        )
    }
}

pub(super) fn acp_update_text(value: &Value) -> Option<&str> {
    let update = value.get("params")?.get("update")?;
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "agent_message_chunk" || kind == "agent_message" {
        if let Some(text) = update
            .get("content")
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
        {
            return Some(text);
        }
        if let Some(text) = update.get("text").and_then(Value::as_str) {
            return Some(text);
        }
    }
    None
}

pub(super) fn prompt_params(session_id: &str, text: &str) -> Value {
    json!({"sessionId":session_id,"prompt":[{"type":"text","text":text}]})
}

pub(super) fn response(frame: &Value) -> Result<Value, String> {
    if frame["error"].is_object() {
        let text = frame["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = if [
            "quota",
            "rate limit",
            "usage limit",
            "resource_exhausted",
            "429",
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            "ACP agent usage limit reached."
        } else {
            "The ACP agent request failed."
        };
        return Err(kind.into());
    }
    Ok(frame["result"].clone())
}

pub async fn run_acp_turn(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    text: &str,
    native: Option<&str>,
    recorder: Option<&super::turn::CommandRecorder>,
) -> Result<(String, String), String> {
    let mut client = AcpClient::spawn(bin, args, cwd).await?;
    client.initialize().await?;
    let session = if let Some(native) = native {
        match client
            .request(
                "session/load",
                json!({ "sessionId": native, "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
                30_000,
            )
            .await
        {
            Ok(_) => native.to_string(),
            Err(_) => new_session(&mut client, cwd).await?,
        }
    } else {
        new_session(&mut client, cwd).await?
    };
    let reply = client.prompt(&session, text, 600_000, recorder).await?;
    client.shutdown().await;
    Ok((session, reply))
}

async fn new_session(client: &mut AcpClient, cwd: &Path) -> Result<String, String> {
    let result = client
        .request(
            "session/new",
            json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
            30_000,
        )
        .await?;
    result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "ACP session/new returned no sessionId".into())
}

pub async fn list_acp_sessions(bin: &str, args: &[&str], cwd: &Path) -> Result<Value, String> {
    let mut client = AcpClient::spawn(bin, args, cwd).await?;
    let init = client.initialize().await?;
    let listed = client
        .request(
            "session/list",
            json!({ "cwd": cwd.to_string_lossy() }),
            30_000,
        )
        .await
        .unwrap_or_else(|_| json!({ "sessions": [] }));
    client.shutdown().await;
    Ok(json!({ "initialize": init, "list": listed }))
}

/// Records ACP execute tool calls as command_execution items.
fn record_acp_tool(recorder: Option<&super::turn::CommandRecorder>, update: &Value) {
    let Some(recorder) = recorder else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind != "tool_call" && kind != "tool_call_update" {
        return;
    }
    let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
        return;
    };
    let tool_kind = update.get("kind").and_then(Value::as_str).unwrap_or("");
    let name = update.get("name").and_then(Value::as_str).unwrap_or("");
    let command = update
        .pointer("/rawInput/command")
        .and_then(Value::as_str)
        .or_else(|| {
            update
                .pointer("/command_result/command")
                .and_then(Value::as_str)
        });
    let is_command = tool_kind == "execute"
        || super::turn::shell_tool(name)
        || update.get("command_result").is_some()
        || (kind == "tool_call" && command.is_some() && tool_kind.is_empty());
    let command = if kind == "tool_call" && is_command {
        Some(command.unwrap_or(""))
    } else if is_command {
        command.or(Some(""))
    } else {
        command
    };
    // Updates without a kind still belong to a command recorded at its start.
    let command = if kind == "tool_call" {
        command.or(if is_command { Some("") } else { None })
    } else {
        command
    };
    let mut output = update
        .get("content")
        .and_then(super::turn::content_text)
        .or_else(|| update.get("rawOutput").and_then(super::turn::content_text));
    if output.as_deref() == Some("") {
        output = None;
    }
    let exit_code = update
        .pointer("/command_result/exit_code")
        .and_then(Value::as_i64)
        .or_else(|| {
            update
                .pointer("/rawOutput/exitCode")
                .and_then(Value::as_i64)
        });
    let status = update.get("status").and_then(Value::as_str);
    let complete = matches!(status, Some("completed" | "failed"));
    let status = match status {
        Some("failed") => Some("failed"),
        Some("completed") => Some("completed"),
        _ => None,
    };
    recorder.update(
        id,
        command,
        output.as_deref(),
        None,
        exit_code,
        status,
        complete,
    );
}
