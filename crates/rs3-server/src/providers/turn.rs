//! Turn execution for Cursor, fx, OpenCode, Antigravity, Kiro, Pi, Muse and ACP registry agents.

use super::acp::run_acp_turn;
use super::process::{free_port, http_local, http_post_json, run_cmd, which, write_line};
use super::{instance_config, OTHER_DRIVERS};
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

pub fn handles_driver(driver: &str) -> bool {
    OTHER_DRIVERS.contains(&driver)
}

pub fn driver_for_instance(state: &AppState, instance_id: &str) -> String {
    let settings = state.settings.current();
    if let Some(driver) = settings
        .pointer(&format!("/providerInstances/{instance_id}/driver"))
        .and_then(Value::as_str)
    {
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

pub async fn run_turn(
    state: &Arc<AppState>,
    thread_id: &str,
    cwd: &str,
    model: Option<&str>,
    runtime_mode: &str,
    native: Option<&str>,
    text: &str,
) -> Result<String, String> {
    let thread = state.db.thread_payload(thread_id).ok_or("thread missing")?;
    let instance_id = thread
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let driver = driver_for_instance(state, instance_id);
    let cfg = instance_config(state, instance_id, &driver);
    let _ = std::fs::create_dir_all(cwd);
    let cwd_path = Path::new(cwd);
    let (session, reply) = match driver.as_str() {
        "cursor" => run_cursor(&cfg, cwd_path, model, text).await?,
        "fx" => {
            let bin = cfg.binary("fx");
            run_acp_turn(&bin, &["acp"], cwd_path, text, native).await?
        }
        "kiro" => {
            let bin = cfg.binary("kiro-cli");
            run_acp_turn(
                &bin,
                &["acp", "--agent-engine=v3", "--auth-method=cli"],
                cwd_path,
                text,
                native,
            )
            .await?
        }
        "antigravity" => {
            let bin = cfg.binary("agy");
            run_acp_turn(&bin, &["acp"], cwd_path, text, native).await?
        }
        "acpRegistry" => {
            let bin = cfg
                .string("commandPath")
                .filter(|v| !v.is_empty())
                .or_else(|| cfg.string("agentId"))
                .unwrap_or_else(|| "acp-agent".into());
            run_acp_turn(&bin, &[], cwd_path, text, native).await?
        }
        "pi" => run_pi(&cfg, cwd_path, model, text).await?,
        "muse" => run_muse(&cfg, cwd_path, model, runtime_mode, text).await?,
        "opencode" => run_opencode(&cfg, cwd_path, model, text).await?,
        other => return Err(format!("no Rust driver for {other}")),
    };
    if !session.is_empty() {
        remember_native(state, thread_id, cwd, &session);
    }
    Ok(reply)
}

fn remember_native(state: &AppState, thread_id: &str, cwd: &str, native: &str) {
    let Some(projection) = state.db.thread_projection(thread_id) else {
        state.db.remember_native_thread(thread_id, native);
        return;
    };
    let run = projection
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .find(|run| {
            matches!(
                run.get("status").and_then(Value::as_str),
                Some("starting" | "running" | "waiting")
            )
        });
    if let Some(run_id) = run.and_then(|run| run.get("id").and_then(Value::as_str)) {
        state
            .db
            .set_native_thread_id(thread_id, run_id, native, cwd);
    } else {
        state.db.remember_native_thread(thread_id, native);
    }
}

async fn run_cursor(
    cfg: &super::InstanceConfig,
    cwd: &Path,
    model: Option<&str>,
    text: &str,
) -> Result<(String, String), String> {
    if let Some(bin) = which("cursor-agent").or_else(|| which("agent")) {
        let bin = bin.to_string_lossy().into_owned();
        let mut args = vec!["--print", "--output-format", "text"];
        let model_owned;
        if let Some(model) = model.filter(|m| *m != "default") {
            model_owned = model.to_string();
            args.push("--model");
            args.push(&model_owned);
        }
        args.push(text);
        let out = run_cmd(&bin, &args, Some(cwd), &[], 600_000).await?;
        if out.code != 0 && out.stdout.trim().is_empty() {
            return Err(if out.stderr.trim().is_empty() {
                format!("cursor-agent exited with {}", out.code)
            } else {
                out.stderr.trim().to_string()
            });
        }
        let reply = if out.stdout.trim().is_empty() {
            "(no reply)".into()
        } else {
            out.stdout
        };
        return Ok((String::new(), reply));
    }
    let key = std::env::var("CURSOR_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| cfg.string("apiKey"))
        .ok_or("Sign in with Grok Build or add CURSOR_API_KEY in provider settings.")?;
    let endpoint =
        std::env::var("CURSOR_BACKEND_URL").unwrap_or_else(|_| "https://api.cursor.com".into());
    let body = json!({
        "prompt": { "text": text },
        "model": model.unwrap_or("composer-2"),
        "source": { "repository": cwd.to_string_lossy() }
    });
    let (status, resp) = http_post_json(
        &format!("{}/v0/agents", endpoint.trim_end_matches('/')),
        Some(&key),
        &body,
        30_000,
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(format!("Cursor agent request returned HTTP {status}"));
    }
    let parsed: Value = serde_json::from_str(&resp).unwrap_or(Value::Null);
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(text) = parsed
        .pointer("/target/text")
        .or_else(|| parsed.get("text"))
        .and_then(Value::as_str)
    {
        return Ok((id, text.to_string()));
    }
    if id.is_empty() {
        return Err("Cursor agent request returned no conversation.".into());
    }
    // Poll conversation until a reply is present.
    for _ in 0..120 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (s, conv) = super::process::http_get(
            &format!(
                "{}/v0/agents/{id}/conversation",
                endpoint.trim_end_matches('/')
            ),
            Some(&key),
            15_000,
        )
        .await?;
        if !(200..300).contains(&s) {
            continue;
        }
        if let Some(reply) = cursor_conversation_text(&conv) {
            return Ok((id, reply));
        }
    }
    Err("Cursor agent did not finish in time.".into())
}

fn cursor_conversation_text(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let messages = parsed.get("messages").and_then(Value::as_array)?;
    let mut reply = String::new();
    for message in messages {
        if message.get("type").and_then(Value::as_str) == Some("assistant")
            || message.get("role").and_then(Value::as_str) == Some("assistant")
        {
            if let Some(text) = message.get("text").and_then(Value::as_str) {
                if !reply.is_empty() {
                    reply.push_str("\n\n");
                }
                reply.push_str(text);
            }
        }
    }
    if reply.is_empty() {
        None
    } else {
        Some(reply)
    }
}

async fn run_pi(
    cfg: &super::InstanceConfig,
    cwd: &Path,
    model: Option<&str>,
    text: &str,
) -> Result<(String, String), String> {
    let bin = cfg.binary("pi");
    let mut cmd = Command::new(&bin);
    cmd.args(["--mode", "rpc"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(model) = model.filter(|m| *m != "default") {
        if let Some((provider, id)) = model.split_once('/') {
            cmd.args(["--provider", provider, "--model", id]);
        } else {
            cmd.args(["--model", model]);
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start pi: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("pi stdin missing")?;
    let stdout = child.stdout.take().ok_or("pi stdout missing")?;
    let mut lines = BufReader::new(stdout).lines();
    write_line(
        &mut stdin,
        &json!({ "id": "t3-prompt", "type": "prompt", "message": text }).to_string(),
    )
    .await?;
    let mut reply = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| "pi prompt timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let Some(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("message_update") {
            if let Some(delta) = value
                .pointer("/assistantMessageEvent/delta")
                .and_then(Value::as_str)
            {
                reply.push_str(delta);
            }
        }
        if value.get("type").and_then(Value::as_str) == Some("agent_end")
            || (value.get("type").and_then(Value::as_str) == Some("response")
                && value.get("id").and_then(Value::as_str) == Some("t3-prompt")
                && value.get("success").and_then(Value::as_bool) == Some(false))
        {
            if value.get("success").and_then(Value::as_bool) == Some(false) {
                let _ = child.kill().await;
                return Err(value
                    .get("error")
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "pi prompt failed".into()));
            }
            if value.get("type").and_then(Value::as_str) == Some("agent_end") {
                break;
            }
        }
        if value.get("type").and_then(Value::as_str) == Some("response")
            && value.get("id").and_then(Value::as_str) == Some("t3-prompt")
            && value.get("success").and_then(Value::as_bool) == Some(true)
            && !reply.is_empty()
        {
            // Keep reading until agent_end when the process streams it.
        }
    }
    let _ = child.kill().await;
    if reply.trim().is_empty() {
        reply = "(no reply)".into();
    }
    Ok((String::new(), reply))
}

async fn run_muse(
    cfg: &super::InstanceConfig,
    cwd: &Path,
    model: Option<&str>,
    runtime_mode: &str,
    text: &str,
) -> Result<(String, String), String> {
    let bin = cfg.binary("muse");
    let mut args = vec!["serve", "--trust-workspace"];
    if runtime_mode == "full-access" {
        args.push("--disable-sandbox");
    }
    let mut child = Command::new(&bin)
        .args(&args)
        .env("MUSE_NO_AUTO_UPDATE", "1")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start muse: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("muse stdin missing")?;
    let stdout = child.stdout.take().ok_or("muse stdout missing")?;
    let mut lines = BufReader::new(stdout).lines();
    jsonrpc_request(
        &mut stdin,
        &mut lines,
        1,
        "initialize",
        json!({
            "clientInfo": { "name": "t3_code", "title": "T3 Code", "version": "1" },
            "capabilities": { "requestedCapabilities": ["sessionMcp"] }
        }),
    )
    .await?;
    let started = jsonrpc_request(
        &mut stdin,
        &mut lines,
        2,
        "session/start",
        json!({
            "workspaceRoot": cwd.to_string_lossy(),
            "providerId": "meta",
            "modelId": model.filter(|m| *m != "default"),
            "approvalMode": if runtime_mode == "full-access" { "allow" } else { "denyUnmatched" }
        }),
    )
    .await?;
    let session = started
        .pointer("/session/sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    write_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "turn/start",
            "params": { "sessionId": session, "input": [{ "type": "text", "text": text }] }
        })
        .to_string(),
    )
    .await?;
    let mut reply = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| "muse turn timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let Some(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("method").and_then(Value::as_str) == Some("item/updated")
            || value.get("method").and_then(Value::as_str) == Some("item/completed")
        {
            if let Some(text) = value.pointer("/params/item/text").and_then(Value::as_str) {
                reply = text.to_string();
            }
        }
        if value.get("method").and_then(Value::as_str) == Some("turn/completed") {
            break;
        }
        if value.get("id").and_then(Value::as_i64) == Some(3) && value.get("error").is_some() {
            let _ = child.kill().await;
            return Err(value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("muse turn failed")
                .to_string());
        }
    }
    let _ = child.kill().await;
    if reply.trim().is_empty() {
        reply = "(no reply)".into();
    }
    Ok((session, reply))
}

async fn jsonrpc_request(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: i64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    write_line(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(),
    )
    .await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| format!("{method} timed out"))?
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{method} closed"))?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            if let Some(err) = value.get("error") {
                return Err(err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(method)
                    .to_string());
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

async fn run_opencode(
    cfg: &super::InstanceConfig,
    cwd: &Path,
    model: Option<&str>,
    text: &str,
) -> Result<(String, String), String> {
    let (base, mut child) = if let Some(url) = cfg.string("serverUrl").filter(|v| !v.is_empty()) {
        (url.trim_end_matches('/').to_string(), None)
    } else {
        let bin = cfg.binary("opencode");
        let port = free_port()?;
        let child = Command::new(&bin)
            .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start opencode serve: {e}"))?;
        let base = format!("http://127.0.0.1:{port}");
        wait_opencode(&base).await?;
        (base, Some(child))
    };
    let created = post_json_local(&format!("{base}/session"), &json!({})).await?;
    let session = created
        .get("id")
        .or_else(|| created.pointer("/data/id"))
        .and_then(Value::as_str)
        .ok_or("OpenCode session.create returned no id")?
        .to_string();
    let mut prompt = json!({ "parts": [{ "type": "text", "text": text }] });
    if let Some(model) = model.filter(|m| *m != "default") {
        if let Some((provider, id)) = model.split_once('/') {
            prompt["model"] = json!({ "providerID": provider, "modelID": id });
        }
    }
    let reply_value = match post_json_local(&format!("{base}/session/{session}/prompt"), &prompt)
        .await
    {
        Ok(v) => v,
        Err(_) => post_json_local(&format!("{base}/session/{session}/message"), &prompt).await?,
    };
    if let Some(mut child) = child.take() {
        let _ = child.kill().await;
    }
    let reply = opencode_reply_text(&reply_value).unwrap_or_else(|| "(no reply)".into());
    Ok((session, reply))
}

async fn wait_opencode(base: &str) -> Result<(), String> {
    for _ in 0..40 {
        if matches!(http_local("GET", &format!("{base}/global/health"), None, 2_000).await, Ok((s, _)) if (200..300).contains(&s))
            || matches!(http_local("GET", &format!("{base}/api/info"), None, 2_000).await, Ok((s, _)) if (200..300).contains(&s))
        {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err("OpenCode server did not become healthy.".into())
}

async fn post_json_local(url: &str, body: &Value) -> Result<Value, String> {
    let (status, text) = http_local("POST", url, Some(body), 600_000).await?;
    if !(200..300).contains(&status) {
        return Err(format!("OpenCode {url} returned HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn opencode_reply_text(value: &Value) -> Option<String> {
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let parts = value
        .get("parts")
        .or_else(|| value.pointer("/info/parts"))
        .and_then(Value::as_array)?;
    let mut reply = String::new();
    for part in parts {
        if part.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                reply.push_str(text);
            }
        }
    }
    if reply.is_empty() {
        None
    } else {
        Some(reply)
    }
}
