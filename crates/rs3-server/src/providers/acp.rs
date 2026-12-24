//! Minimal ACP JSON-RPC client used by fx, Kiro, Antigravity and registry agents.

use super::process::write_line;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::timeout;

pub struct AcpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    next_id: u64,
}

impl AcpClient {
    pub async fn spawn(bin: &str, args: &[&str], cwd: &Path) -> Result<Self, String> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {bin}: {e}"))?;
        let stdin = child.stdin.take().ok_or("ACP stdin missing")?;
        let stdout = child.stdout.take().ok_or("ACP stdout missing")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }

    pub async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        write_line(&mut self.stdin, &msg.to_string()).await?;
        let deadline = Duration::from_millis(timeout_ms);
        timeout(deadline, self.read_until_id(id))
            .await
            .map_err(|_| format!("ACP {method} timed out"))?
    }

    async fn read_until_id(&mut self, id: u64) -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("ACP agent closed stdout".into());
            }
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) == Some(id)
                || value.get("id").and_then(Value::as_i64) == Some(id as i64)
            {
                if let Some(err) = value.get("error") {
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("ACP request failed");
                    return Err(message.to_string());
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    /// Reads session/update notifications until the matching prompt response arrives.
    pub async fn prompt(
        &mut self,
        session_id: &str,
        text: &str,
        timeout_ms: u64,
    ) -> Result<String, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }]
            }
        });
        write_line(&mut self.stdin, &msg.to_string()).await?;
        timeout(Duration::from_millis(timeout_ms), self.collect_prompt(id))
            .await
            .map_err(|_| "ACP prompt timed out".to_string())?
    }

    async fn collect_prompt(&mut self, id: u64) -> Result<String, String> {
        let mut reply = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if value.get("method").and_then(Value::as_str) == Some("session/update") {
                if let Some(text) = acp_update_text(&value) {
                    reply.push_str(&text);
                }
                continue;
            }
            if value.get("id").and_then(Value::as_u64) == Some(id)
                || value.get("id").and_then(Value::as_i64) == Some(id as i64)
            {
                if let Some(err) = value.get("error") {
                    return Err(err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("ACP prompt failed")
                        .to_string());
                }
                break;
            }
        }
        if reply.trim().is_empty() {
            Ok("(no reply)".into())
        } else {
            Ok(reply)
        }
    }

    pub async fn initialize(&mut self) -> Result<Value, String> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": false
                },
                "clientInfo": { "name": "rs3code", "version": env!("CARGO_PKG_VERSION") }
            }),
            30_000,
        )
        .await
    }

    pub async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

fn acp_update_text(value: &Value) -> Option<String> {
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
            return Some(text.to_string());
        }
        if let Some(text) = update.get("text").and_then(Value::as_str) {
            return Some(text.to_string());
        }
    }
    None
}

pub async fn run_acp_turn(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    text: &str,
    native: Option<&str>,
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
    let reply = client.prompt(&session, text, 600_000).await?;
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
