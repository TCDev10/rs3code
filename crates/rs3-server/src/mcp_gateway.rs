//! MCP apps, gateway listing/sign-in, and /mcp/up relay.

use crate::auth::now_ms;
use crate::integrations::{
    fail_tagged, json_status, now_iso, read_body, setting_bool, sha256_b64, turn_item,
    write_secret, GatewayBinding, PendingMcpSignIn, RpcError,
};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

const MODEL_CONTEXT_MAX: usize = 16 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

fn app_error(thread_id: &str, reason: &str) -> RpcError {
    fail_tagged(
        "McpAppRequestError",
        json!({ "threadId": thread_id, "reason": reason }),
    )
}

fn sign_in_error(server: &str, detail: impl Into<String>) -> RpcError {
    let detail = detail.into();
    fail_tagged(
        "ProviderMcpSignInError",
        json!({ "server": server, "detail": detail, "message": detail }),
    )
}

fn bounded_name(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    if text.trim().is_empty() || text.len() > 256 {
        None
    } else {
        Some(text)
    }
}

fn read_mcp_app_reference(value: &Value) -> Option<(String, String)> {
    let attachment = value.get("attachmentId").and_then(bounded_name)?;
    let server = value.get("server").and_then(bounded_name)?;
    let tool = value.get("tool").and_then(bounded_name)?;
    let resource = value.get("resourceUri").and_then(Value::as_str)?;
    if attachment.is_empty() || resource.len() > 4096 || !resource.starts_with("ui://") {
        return None;
    }
    Some((server.to_string(), tool.to_string()))
}

fn find_t3_mcp_app(value: &Value, depth: u8) -> Option<(String, String)> {
    if depth > 4 {
        return None;
    }
    if let Some(app) = value.get("t3McpApp").and_then(read_mcp_app_reference) {
        return Some(app);
    }
    if let Some(text) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            return find_t3_mcp_app(&parsed, depth + 1);
        }
        return None;
    }
    if let Some(nested) = value
        .get("structuredContent")
        .or_else(|| value.get("content"))
    {
        if let Some(app) = find_t3_mcp_app(nested, depth + 1) {
            return Some(app);
        }
    }
    if let Some(items) = value.as_array() {
        for item in items.iter().take(32) {
            if let Some(app) = find_t3_mcp_app(item, depth + 1) {
                return Some(app);
            }
            if let Some(text) = item.get("text") {
                if let Some(app) = find_t3_mcp_app(text, depth + 1) {
                    return Some(app);
                }
            }
        }
    }
    None
}

fn mcp_app_from_item(item: &Value) -> Option<(String, String)> {
    if item.get("type").and_then(Value::as_str) != Some("dynamic_tool") {
        return None;
    }
    let tool_name = item.get("toolName").and_then(Value::as_str)?;
    if !tool_name.contains('.') && !tool_name.starts_with("mcp__") {
        return None;
    }
    let (server, tool) = find_t3_mcp_app(item.get("output")?, 0)?;
    let claude = format!("mcp__{server}__{tool}");
    if tool_name == format!("{server}.{tool}") || tool_name == claude {
        Some((server, tool))
    } else {
        None
    }
}

fn resolve_app(
    state: &AppState,
    thread_id: &str,
    item_id: &str,
) -> Result<(Value, String, String), RpcError> {
    let body = turn_item(state, thread_id, item_id)
        .ok_or_else(|| app_error(thread_id, "request-failed"))?;
    let item = body.get("item").cloned().unwrap_or(Value::Null);
    if item.is_null() {
        return Err(app_error(thread_id, "not-an-app"));
    }
    let Some((server, tool)) = mcp_app_from_item(&item) else {
        return Err(app_error(thread_id, "not-an-app"));
    };
    if item
        .get("providerThreadId")
        .map(|v| v.is_null())
        .unwrap_or(true)
    {
        return Err(app_error(thread_id, "not-an-app"));
    }
    Ok((item, server, tool))
}

pub enum McpBridgeRequest {
    ListTools {
        server: String,
        reply: tokio::sync::oneshot::Sender<Result<Vec<Value>, String>>,
    },
    CallTool {
        server: String,
        tool: String,
        arguments: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    },
    ReadResource {
        server: String,
        uri: String,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    },
}

static LIVE_MCP_BRIDGES: std::sync::Mutex<
    Option<HashMap<String, tokio::sync::mpsc::Sender<McpBridgeRequest>>>,
> = std::sync::Mutex::new(None);

pub struct McpBridgeGuard {
    keys: Vec<String>,
}

impl Drop for McpBridgeGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = LIVE_MCP_BRIDGES.lock() {
            if let Some(map) = guard.as_mut() {
                for key in &self.keys {
                    map.remove(key);
                }
            }
        }
    }
}

pub fn register_live_mcp_bridge(
    keys: Vec<String>,
) -> (
    McpBridgeGuard,
    tokio::sync::mpsc::Receiver<McpBridgeRequest>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    let mut guard = LIVE_MCP_BRIDGES.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    for key in &keys {
        if !key.is_empty() {
            map.insert(key.clone(), tx.clone());
        }
    }
    (McpBridgeGuard { keys }, rx)
}

fn lookup_live_mcp_bridge(
    session_id: &str,
    thread_id: &str,
) -> Option<tokio::sync::mpsc::Sender<McpBridgeRequest>> {
    let guard = LIVE_MCP_BRIDGES.lock().unwrap();
    let map = guard.as_ref()?;
    map.get(session_id)
        .or_else(|| map.get(thread_id))
        .filter(|tx| !tx.is_closed())
        .cloned()
}

pub fn mcp_app_tool_callable_by_app(meta: Option<&Value>) -> bool {
    let visibility = meta
        .and_then(|m| m.get("ui"))
        .and_then(|ui| ui.get("visibility"));
    match visibility.and_then(Value::as_array) {
        Some(arr) => arr.iter().any(|v| v.as_str() == Some("app")),
        None => true,
    }
}

pub fn claude_mcp_tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    format!("mcp__{}__{}", clean(server), clean(tool))
}

fn tool_read_only_hint(tool: &Value) -> bool {
    tool.get("annotations")
        .and_then(|a| a.get("readOnlyHint"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn tool_title(tool: &Value) -> Option<&str> {
    tool.get("annotations")
        .and_then(|a| a.get("title"))
        .and_then(Value::as_str)
}

fn resolve_session_id(
    state: &AppState,
    thread_id: &str,
    provider_thread_id: &str,
) -> Result<String, RpcError> {
    let projection = state
        .db
        .thread_projection(thread_id)
        .ok_or_else(|| app_error(thread_id, "request-failed"))?;
    let provider_thread = projection
        .get("providerThreads")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|t| t.get("id").and_then(Value::as_str) == Some(provider_thread_id))
        });
    let Some(session_id) = provider_thread
        .and_then(|t| t.get("providerSessionId"))
        .and_then(Value::as_str)
    else {
        return Err(app_error(thread_id, "session-stopped"));
    };
    let live = projection
        .get("providerSessions")
        .and_then(Value::as_array)
        .map(|sessions| {
            sessions.iter().any(|session| {
                session.get("id").and_then(Value::as_str) == Some(session_id)
                    && matches!(
                        session.get("status").and_then(Value::as_str),
                        Some("ready" | "running" | "starting" | "idle")
                    )
            })
        })
        .unwrap_or(false)
        || state
            .integrations
            .mcp_sessions
            .lock()
            .unwrap()
            .values()
            .any(|s| {
                s.thread_id == thread_id
                    && s.provider_session_id == session_id
                    && s.expires_at_ms > now_ms()
            });
    if !live {
        return Err(app_error(thread_id, "session-stopped"));
    }
    Ok(session_id.to_owned())
}

async fn bridge_list_tools(
    bridge: &tokio::sync::mpsc::Sender<McpBridgeRequest>,
    thread_id: &str,
    server: &str,
) -> Result<Vec<Value>, RpcError> {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    bridge
        .send(McpBridgeRequest::ListTools {
            server: server.to_owned(),
            reply: reply_tx,
        })
        .await
        .map_err(|_| app_error(thread_id, "session-stopped"))?;
    tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx)
        .await
        .map_err(|_| app_error(thread_id, "request-failed"))?
        .map_err(|_| app_error(thread_id, "session-stopped"))?
        .map_err(|_| app_error(thread_id, "request-failed"))
}

pub async fn app_tool_info(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input.get("itemId").and_then(Value::as_str).unwrap_or("");
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    let (item, server, _) = resolve_app(state, thread_id, item_id)?;
    let provider_thread = item
        .get("providerThreadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = resolve_session_id(state, thread_id, provider_thread)?;
    let bridge = lookup_live_mcp_bridge(&session_id, thread_id)
        .ok_or_else(|| app_error(thread_id, "session-stopped"))?;
    let tools = bridge_list_tools(&bridge, thread_id, &server).await?;
    let tool = tools
        .into_iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name));
    let callable = tool
        .as_ref()
        .is_some_and(|t| mcp_app_tool_callable_by_app(t.get("_meta")));
    let read_only = tool.as_ref().is_some_and(tool_read_only_hint);
    let mut out = json!({
        "callable": callable,
        "readOnly": read_only,
    });
    if let Some(t) = &tool {
        if let Some(title) = tool_title(t) {
            out["title"] = json!(title);
        }
        out["tool"] = t.clone();
    }
    Ok(out)
}

pub async fn app_call_tool(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input.get("itemId").and_then(Value::as_str).unwrap_or("");
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = input.get("arguments").cloned().unwrap_or(json!({}));
    let (item, server, _) = resolve_app(state, thread_id, item_id)?;
    let provider_thread = item
        .get("providerThreadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = resolve_session_id(state, thread_id, provider_thread)?;
    let bridge = lookup_live_mcp_bridge(&session_id, thread_id)
        .ok_or_else(|| app_error(thread_id, "session-stopped"))?;
    let tools = bridge_list_tools(&bridge, thread_id, &server).await?;
    let tool = tools
        .into_iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name));
    if !tool
        .as_ref()
        .is_some_and(|t| mcp_app_tool_callable_by_app(t.get("_meta")))
    {
        return Err(app_error(thread_id, "tool-not-callable"));
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    bridge
        .send(McpBridgeRequest::CallTool {
            server,
            tool: name.to_owned(),
            arguments,
            reply: reply_tx,
        })
        .await
        .map_err(|_| app_error(thread_id, "session-stopped"))?;
    tokio::time::timeout(std::time::Duration::from_secs(60), reply_rx)
        .await
        .map_err(|_| app_error(thread_id, "request-failed"))?
        .map_err(|_| app_error(thread_id, "session-stopped"))?
        .map_err(|_| app_error(thread_id, "request-failed"))
}

pub async fn app_read_resource(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input.get("itemId").and_then(Value::as_str).unwrap_or("");
    let uri = input.get("uri").and_then(Value::as_str).unwrap_or("");
    let (item, server, _) = resolve_app(state, thread_id, item_id)?;
    let provider_thread = item
        .get("providerThreadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = resolve_session_id(state, thread_id, provider_thread)?;
    let bridge = lookup_live_mcp_bridge(&session_id, thread_id)
        .ok_or_else(|| app_error(thread_id, "session-stopped"))?;
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    bridge
        .send(McpBridgeRequest::ReadResource {
            server,
            uri: uri.to_owned(),
            reply: reply_tx,
        })
        .await
        .map_err(|_| app_error(thread_id, "session-stopped"))?;
    tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx)
        .await
        .map_err(|_| app_error(thread_id, "request-failed"))?
        .map_err(|_| app_error(thread_id, "session-stopped"))?
        .map_err(|_| app_error(thread_id, "request-failed"))
}

fn descends_from(state: &AppState, thread_id: &str, ancestor: &str) -> bool {
    let mut current = Some(thread_id.to_string());
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        if !seen.insert(id.clone()) {
            break;
        }
        current = state.db.thread_payload(&id).and_then(|t| {
            let lineage = t.get("lineage")?;
            if lineage.get("relationshipToParent").and_then(Value::as_str) == Some("fork") {
                lineage
                    .get("parentThreadId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                None
            }
        });
    }
    false
}

pub fn app_update_context(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input.get("itemId").and_then(Value::as_str).unwrap_or("");
    let conversation = input
        .get("conversationThreadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (_item, server, tool) = resolve_app(state, thread_id, item_id)?;
    if !descends_from(state, conversation, thread_id) {
        return Err(app_error(thread_id, "not-an-app"));
    }
    let mut texts = Vec::new();
    if let Some(blocks) = input.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("text")
                || block.get("text").and_then(Value::as_str).is_none()
            {
                return Err(app_error(thread_id, "unsupported-content"));
            }
            texts.push(
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
        }
    }
    if let Some(structured) = input.get("structuredContent") {
        texts.push(structured.to_string());
    }
    let text = texts.join("\n");
    if text.len() > MODEL_CONTEXT_MAX {
        return Err(app_error(thread_id, "request-failed"));
    }
    if text.trim().is_empty() {
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM mcp_app_model_context WHERE thread_id = ?1 AND item_id = ?2",
                    params![conversation, item_id],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
            .map_err(|_| app_error(thread_id, "request-failed"))?;
    } else {
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO mcp_app_model_context (thread_id, item_id, server, tool, text, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![conversation, item_id, server, tool, text, now_iso()],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
            .map_err(|_| app_error(thread_id, "request-failed"))?;
    }
    Ok(Value::Null)
}

fn configured_servers(state: &AppState) -> Vec<(String, Value)> {
    let settings = state.settings.current();
    let mut out: Vec<(String, Value)> = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn effective_servers_for_thread(settings: &Value, thread: Option<&Value>) -> Vec<(String, Value)> {
    let mut servers = serde_json::Map::new();
    if let Some(map) = settings.get("mcpServers").and_then(Value::as_object) {
        for (name, cfg) in map {
            servers.insert(name.clone(), cfg.clone());
        }
    }
    if let Some(project_id) = thread
        .and_then(|t| t.get("projectId"))
        .and_then(Value::as_str)
    {
        if let Some(overrides) = settings
            .pointer(&format!(
                "/projectSettingsOverrides/{project_id}/mcpServers"
            ))
            .and_then(Value::as_object)
        {
            for (name, entry) in overrides {
                if let Some(transport) = entry.get("transport") {
                    let enabled = entry
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .or_else(|| {
                            servers
                                .get(name)
                                .and_then(|cfg| cfg.get("enabled"))
                                .and_then(Value::as_bool)
                        })
                        .unwrap_or(true);
                    let mut cfg = entry.clone();
                    if let Some(obj) = cfg.as_object_mut() {
                        obj.insert("transport".into(), transport.clone());
                        obj.insert("enabled".into(), json!(enabled));
                    }
                    servers.insert(name.clone(), cfg);
                } else if let Some(enabled) = entry.get("enabled").and_then(Value::as_bool) {
                    if let Some(existing) = servers.get_mut(name).and_then(Value::as_object_mut) {
                        existing.insert("enabled".into(), json!(enabled));
                    }
                }
            }
        }
    }
    if let Some(overrides) = thread
        .and_then(|t| t.pointer("/toolOverrides/mcpServers"))
        .and_then(Value::as_object)
    {
        for (name, rule) in overrides {
            if let Some(enabled) = rule.as_bool() {
                if let Some(existing) = servers.get_mut(name).and_then(Value::as_object_mut) {
                    existing.insert("enabled".into(), json!(enabled));
                }
            }
        }
    }
    let mut out: Vec<(String, Value)> = servers
        .into_iter()
        .filter(|(_, cfg)| cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn transport_of(cfg: &Value) -> &Value {
    cfg.get("transport").unwrap_or(cfg)
}

fn summary_of(transport: &Value) -> String {
    if transport.get("type").and_then(Value::as_str) == Some("stdio") {
        let cmd = transport
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let args = transport
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        if args.is_empty() {
            cmd.to_string()
        } else {
            format!("{cmd} {args}")
        }
    } else {
        transport
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

fn credential_ok(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && crate::integrations::is_loopback_host(parsed.host_str().unwrap_or("")))
}

fn oauth_secret_name(name: &str, url: &str) -> String {
    let digest = sha256_b64(&format!("{name}\0{url}"));
    format!("mcp-client-oauth-{}", &digest[..digest.len().min(32)])
}

fn holds_token(state: &AppState, name: &str, url: &str) -> bool {
    crate::integrations::read_secret(state, &oauth_secret_name(name, url))
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|token| {
            token.get("refreshToken").is_some()
                || token
                    .get("expiresAt")
                    .and_then(Value::as_i64)
                    .map(|exp| exp > now_ms())
                    .unwrap_or(true)
        })
        .unwrap_or(false)
}

async fn probe_sign_in(state: &AppState, url: &str) -> &'static str {
    match state
        .integrations
        .http
        .get(url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
    {
        Ok(res) => {
            let www = res
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if res.status().as_u16() == 401 || www.to_ascii_lowercase().contains("bearer") {
                "signed-out"
            } else {
                "no-sign-in"
            }
        }
        Err(_) => "unreachable",
    }
}

pub async fn servers(state: &AppState) -> Result<Value, RpcError> {
    let enabled = setting_bool(state, "mcpGatewayEnabled");
    let disabled: Vec<String> = state
        .settings
        .current()
        .get("disabledAgentMcpServers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut servers = Vec::new();
    for (name, cfg) in configured_servers(state) {
        let transport = transport_of(&cfg);
        let summary = summary_of(transport);
        let http = transport.get("type").and_then(Value::as_str) != Some("stdio");
        let url = transport.get("url").and_then(Value::as_str).unwrap_or("");
        let unavailable = if !http {
            Some("runs-locally")
        } else if cfg.get("enabled").and_then(Value::as_bool) == Some(false)
            || disabled.iter().any(|d| d == &name)
        {
            Some("turned-off")
        } else if !credential_ok(url) {
            Some("insecure-address")
        } else if !enabled {
            Some("labs-off")
        } else {
            None
        };
        let holds = http && holds_token(state, &name, url);
        let sign_in = if holds {
            "signed-in"
        } else if !http
            || unavailable == Some("runs-locally")
            || unavailable == Some("insecure-address")
        {
            "no-sign-in"
        } else {
            probe_sign_in(state, url).await
        };
        let mut row = json!({
            "name": name,
            "summary": summary,
            "signIn": sign_in,
        });
        if let Some(reason) = unavailable {
            row["unavailable"] = json!(reason);
        }
        servers.push(row);
    }
    Ok(json!({ "enabled": enabled, "servers": servers }))
}

pub async fn server_icons(state: &AppState) -> Result<Value, RpcError> {
    let mut icons = serde_json::Map::new();
    for (name, cfg) in configured_servers(state) {
        let transport = transport_of(&cfg);
        if transport.get("type").and_then(Value::as_str) == Some("stdio") {
            continue;
        }
        let url = transport.get("url").and_then(Value::as_str).unwrap_or("");
        if let Ok(parsed) = reqwest::Url::parse(url) {
            let favicon = format!(
                "{}://{}/favicon.ico",
                parsed.scheme(),
                parsed.host_str().unwrap_or("")
            );
            if let Ok(res) = state.integrations.http.get(&favicon).send().await {
                if res.status().is_success() {
                    if let Ok(bytes) = res.bytes().await {
                        if !bytes.is_empty() && bytes.len() < 64 * 1024 {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            icons.insert(name, json!(format!("data:image/x-icon;base64,{b64}")));
                        }
                    }
                }
            }
        }
    }
    Ok(json!({ "icons": icons }))
}

fn find_server(state: &AppState, name: &str) -> Option<(String, String)> {
    configured_servers(state)
        .into_iter()
        .find(|(n, _)| n == name)
        .and_then(|(n, cfg)| {
            let transport = transport_of(&cfg);
            transport
                .get("url")
                .and_then(Value::as_str)
                .map(|url| (n, url.to_string()))
        })
}

pub async fn sign_in_start(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let name = input.get("server").and_then(Value::as_str).unwrap_or("");
    if !setting_bool(state, "mcpGatewayEnabled") {
        return Err(sign_in_error(
            name,
            "Turn on Labs → MCP gateway to sign servers in here.",
        ));
    }
    let Some((_, url)) = find_server(state, name) else {
        return Err(sign_in_error(
            name,
            format!("{name} isn't one of this environment's servers."),
        ));
    };
    if !credential_ok(&url) {
        return Err(sign_in_error(
            name,
            format!("T3 Code can't sign {name} in for the gateway."),
        ));
    }
    let parsed = reqwest::Url::parse(&url)
        .map_err(|_| sign_in_error(name, format!("{name} doesn't offer an OAuth sign-in.")))?;
    let origin = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
    let meta_url = format!("{origin}/.well-known/oauth-authorization-server");
    let meta: Value = match state.integrations.http.get(&meta_url).send().await {
        Ok(res) if res.status().is_success() => res.json().await.unwrap_or(Value::Null),
        _ => {
            return Err(sign_in_error(
                name,
                format!("{name} doesn't offer an OAuth sign-in."),
            ));
        }
    };
    let authorization = meta
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| sign_in_error(name, format!("{name} doesn't offer an OAuth sign-in.")))?;
    let token_endpoint = meta
        .get("token_endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let issuer = meta
        .get("issuer")
        .and_then(Value::as_str)
        .unwrap_or(&origin)
        .to_string();
    let verifier = crate::integrations::random_b64(32);
    let challenge = sha256_b64(&verifier);
    let port = 20_000 + (rand::random::<u16>() % 40_000);
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let client_id = format!("t3-{}", crate::integrations::random_hex(8));
    let authorization_url = format!(
        "{authorization}?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&resource={}",
        crate::integrations::percent_encode(&client_id),
        crate::integrations::percent_encode(&redirect),
        crate::integrations::percent_encode(&challenge),
        crate::integrations::percent_encode(&url),
    );
    state.integrations.oauth_pending.lock().unwrap().insert(
        name.to_string(),
        PendingMcpSignIn {
            server: name.to_string(),
            url,
            verifier,
            redirect_uri: redirect,
            client_id,
            token_endpoint,
            issuer,
            started_at_ms: now_ms(),
        },
    );
    Ok(json!({ "authorizationUrl": authorization_url }))
}

pub async fn sign_in_complete(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let name = input.get("server").and_then(Value::as_str).unwrap_or("");
    let callback = input
        .get("callbackUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pending = state
        .integrations
        .oauth_pending
        .lock()
        .unwrap()
        .remove(name)
        .ok_or_else(|| sign_in_error(name, format!("Start the sign-in to {name} again.")))?;
    if now_ms() - pending.started_at_ms > 10 * 60 * 1000 {
        return Err(sign_in_error(
            name,
            format!("Start the sign-in to {name} again."),
        ));
    }
    let parsed = reqwest::Url::parse(callback)
        .map_err(|_| sign_in_error(name, "The callback address was not valid."))?;
    let code = parsed
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .ok_or_else(|| sign_in_error(name, "The sign-in was not approved."))?;
    let body = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        crate::integrations::percent_encode(&code),
        crate::integrations::percent_encode(&pending.redirect_uri),
        crate::integrations::percent_encode(&pending.client_id),
        crate::integrations::percent_encode(&pending.verifier),
    );
    let res = state
        .integrations
        .http
        .post(&pending.token_endpoint)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|_| sign_in_error(name, format!("{name} didn't accept the client.")))?;
    let token: Value = res.json().await.unwrap_or(Value::Null);
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| sign_in_error(name, format!("{name} didn't accept the client.")))?;
    let stored = json!({
        "accessToken": access,
        "refreshToken": token.get("refresh_token"),
        "expiresAt": token.get("expires_in").and_then(Value::as_i64).map(|s| now_ms() + s * 1000),
        "tokenEndpoint": pending.token_endpoint,
        "clientId": pending.client_id,
        "issuer": pending.issuer,
        "url": pending.url,
    });
    write_secret(
        state,
        &oauth_secret_name(name, &pending.url),
        stored.to_string().as_bytes(),
    )
    .map_err(|_| sign_in_error(name, format!("Couldn't save the sign-in to {name}.")))?;
    Ok(json!({ "signedInAt": now_iso() }))
}

pub fn sign_out(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let name = input.get("server").and_then(Value::as_str).unwrap_or("");
    let Some((_, url)) = find_server(state, name) else {
        return Err(sign_in_error(
            name,
            format!("{name} isn't one of this environment's servers."),
        ));
    };
    crate::integrations::remove_secret(state, &oauth_secret_name(name, &url));
    Ok(Value::Null)
}

fn resolve_mcp_session(
    state: &AppState,
    bearer: &str,
) -> Option<crate::integrations::McpProviderSession> {
    let hash = sha256_b64(bearer);
    let sessions = state.integrations.mcp_sessions.lock().unwrap();
    sessions
        .get(&hash)
        .cloned()
        .filter(|s| s.expires_at_ms > now_ms())
}

pub fn issue_provider_credential(
    state: &AppState,
    thread_id: &str,
    provider_session_id: &str,
) -> String {
    let token = crate::integrations::random_b64(32);
    let hash = sha256_b64(&token);
    state.integrations.mcp_sessions.lock().unwrap().insert(
        hash.clone(),
        crate::integrations::McpProviderSession {
            thread_id: thread_id.to_string(),
            provider_session_id: provider_session_id.to_string(),
            expires_at_ms: now_ms() + 24 * 60 * 60 * 1000,
        },
    );
    let settings = state.settings.current();
    let thread = state.db.thread_payload(thread_id);
    let servers = effective_servers_for_thread(&settings, thread.as_ref())
        .into_iter()
        .filter_map(|(name, cfg)| {
            transport_of(&cfg)
                .get("url")
                .and_then(Value::as_str)
                .map(|url| (name, url.to_string()))
        })
        .collect();
    state.integrations.gateway.lock().unwrap().insert(
        hash,
        GatewayBinding {
            thread_id: thread_id.to_string(),
            credential: token.clone(),
            servers,
            sessions: HashMap::new(),
        },
    );
    token
}

pub(crate) fn revoke_provider_session(state: &AppState, session: &str) {
    let removed = {
        let mut sessions = state.integrations.mcp_sessions.lock().unwrap();
        let removed: Vec<_> = sessions
            .iter()
            .filter(|(_, info)| info.provider_session_id == session)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &removed {
            sessions.remove(key);
        }
        removed
    };
    let mut gateways = state.integrations.gateway.lock().unwrap();
    for key in removed {
        gateways.remove(&key);
    }
}

pub(crate) fn provider_servers(state: &AppState, thread: &str, session: &str) -> Vec<Value> {
    if !setting_bool(state, "mcpGatewayEnabled") {
        return Vec::new();
    }
    let settings = state.settings.current();
    let thread_payload = state.db.thread_payload(thread);
    let names: Vec<_> = effective_servers_for_thread(&settings, thread_payload.as_ref())
        .into_iter()
        .filter(|(_, config)| transport_of(config)["url"].as_str().is_some())
        .map(|(name, _)| name)
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    let credential = issue_provider_credential(state, thread, session);
    let loopback = if state.bootstrap.host.contains(':') {
        "[::1]"
    } else {
        "127.0.0.1"
    };
    names
        .into_iter()
        .map(|name| {
            let path: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
            json!({
                "type":"http","name":name,
                "url":format!("http://{loopback}:{}/mcp/up/{path}",state.bootstrap.port),
                "headers":[{"name":"Authorization","value":format!("Bearer {credential}")}],
            })
        })
        .collect()
}

fn routed_url(state: &AppState, bearer: &str, name: &str) -> Option<String> {
    let hash = sha256_b64(bearer);
    let gateway = state.integrations.gateway.lock().unwrap();
    gateway
        .get(&hash)
        .and_then(|binding| binding.servers.get(name).cloned())
}

pub async fn relay(state: Arc<AppState>, req: Request) -> Response {
    let (method, uri, headers, body) = read_body(req).await;
    if headers.get(axum::http::header::ORIGIN).is_some() {
        return crate::integrations::empty_status(StatusCode::FORBIDDEN);
    }
    let path = crate::integrations::percent_decode(uri.path());
    let name = path.strip_prefix("/mcp/up/").unwrap_or("");
    if name.is_empty() || name.contains('/') {
        return crate::integrations::empty_status(StatusCode::NOT_FOUND);
    }
    if method != axum::http::Method::POST
        && method != axum::http::Method::GET
        && method != axum::http::Method::DELETE
    {
        let mut res = crate::integrations::empty_status(StatusCode::METHOD_NOT_ALLOWED);
        res.headers_mut().insert(
            axum::http::header::ALLOW,
            HeaderValue::from_static("GET, POST, DELETE"),
        );
        return res;
    }
    let bearer = crate::integrations::bearer(&headers).unwrap_or_default();
    let Some(scope) = resolve_mcp_session(&state, &bearer) else {
        let mut res = json_status(
            StatusCode::UNAUTHORIZED,
            json!({
                "error": "invalid_mcp_credential",
                "message": "A valid T3 Code MCP credential is required.",
            }),
        );
        res.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer error=\"invalid_token\""),
        );
        return res;
    };
    if !setting_bool(&state, "mcpGatewayEnabled") {
        return crate::integrations::empty_status(StatusCode::NOT_FOUND);
    }
    let Some(url) = routed_url(&state, &bearer, name) else {
        return crate::integrations::empty_status(StatusCode::NOT_FOUND);
    };
    if find_server(&state, name).map(|(_, current)| current) != Some(url.clone()) {
        return crate::integrations::empty_status(StatusCode::NOT_FOUND);
    }
    if method == axum::http::Method::POST && body.len() > MAX_REQUEST_BYTES {
        return crate::integrations::empty_status(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let token = crate::integrations::read_secret(&state, &oauth_secret_name(name, &url))
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| {
            v.get("accessToken")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let Some(token) = token else {
        return json_status(
            StatusCode::UNAUTHORIZED,
            json!({
                "error": "mcp_sign_in_required",
                "message": format!("Sign in to {name} in T3 Code, then try again."),
            }),
        );
    };
    let mut builder = match method {
        axum::http::Method::GET => state.integrations.http.get(&url),
        axum::http::Method::DELETE => state.integrations.http.delete(&url),
        _ => state.integrations.http.post(&url).body(body.to_vec()),
    };
    builder = builder.bearer_auth(&token);
    if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, ct.clone());
    }
    if let Some(accept) = headers.get(axum::http::header::ACCEPT) {
        builder = builder.header(axum::http::header::ACCEPT, accept.clone());
    }
    let _ = scope;
    match builder.send().await {
        Ok(upstream) => {
            if upstream.status().is_redirection() {
                return json_status(
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": "mcp_upstream_redirect", "message": format!("{name} answered with a redirect.") }),
                );
            }
            let status =
                StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = upstream
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut res = (status, Bytes::from(bytes.to_vec())).into_response();
            if let Ok(v) = HeaderValue::from_str(&content_type) {
                res.headers_mut()
                    .insert(axum::http::header::CONTENT_TYPE, v);
            }
            res.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-transform"),
            );
            res
        }
        Err(_) => json_status(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "mcp_upstream_unreachable", "message": format!("{name} did not answer.") }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::{insert_thread, test_state};

    #[tokio::test]
    async fn app_request_without_item_is_not_an_app() {
        let (_home, state) = test_state();
        insert_thread(
            &state,
            &json!({
                "id": "thread-m",
                "projectId": "p",
                "title": "M",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        let err = app_tool_info(
            &state,
            &json!({ "threadId": "thread-m", "itemId": "missing", "name": "x" }),
        )
        .await
        .unwrap_err();
        match err {
            RpcError::Fail(v) => {
                assert_eq!(v["_tag"], "McpAppRequestError");
                assert_eq!(v["reason"], "not-an-app");
            }
            _ => panic!("fail"),
        }
    }

    #[tokio::test]
    async fn gateway_lists_configured_servers() {
        let (_home, state) = test_state();
        state.settings.apply_patch(&json!({
            "mcpGatewayEnabled": true,
            "mcpServers": {
                "docs": { "transport": { "type": "http", "url": "https://example.test/mcp" } },
                "disabled": { "enabled": false, "transport": { "type": "http", "url": "https://disabled.example.test/mcp" } },
                "local": { "transport": { "type": "stdio", "command": "npx", "args": ["server"] } }
            }
        }));
        let listed = servers(&state).await.unwrap();
        assert_eq!(listed["enabled"], true);
        let rows = listed["servers"].as_array().unwrap();
        let names: Vec<_> = rows
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"docs".to_string()));
        assert!(names.contains(&"disabled".to_string()));
        assert!(names.contains(&"local".to_string()));
        let disabled = rows.iter().find(|s| s["name"] == "disabled").unwrap();
        assert_eq!(disabled["unavailable"], "turned-off");
        let local = rows.iter().find(|s| s["name"] == "local").unwrap();
        assert_eq!(local["unavailable"], "runs-locally");
        let (found_name, found_url) = find_server(&state, "disabled").unwrap();
        assert_eq!(found_name, "disabled");
        assert_eq!(found_url, "https://disabled.example.test/mcp");
    }

    #[tokio::test]
    async fn gateway_refuses_missing_credential() {
        let (_home, state) = test_state();
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/mcp/up/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = relay(state, req).await;
        assert_eq!(res.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gateway_asks_for_sign_in_when_routed() {
        let (_home, state) = test_state();
        state.settings.apply_patch(&json!({
            "mcpGatewayEnabled": true,
            "mcpServers": {
                "docs": { "transport": { "type": "http", "url": "https://example.test/mcp" } }
            }
        }));
        let token = issue_provider_credential(&state, "thread-g", "session-g");
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/mcp/up/docs")
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let res = relay(state, req).await;
        assert_eq!(res.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn model_context_roundtrip() {
        let (_home, state) = test_state();
        insert_thread(
            &state,
            &json!({
                "id": "thread-app",
                "projectId": "p",
                "title": "App",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, ?2, 1, 'dynamic_tool', 'completed', ?3, ?4)",
                    params![
                        "item-1",
                        "thread-app",
                        now_iso(),
                        json!({
                            "id": "item-1",
                            "type": "dynamic_tool",
                            "toolName": "bank.transfer",
                            "providerThreadId": "pt-1",
                            "output": {
                                "t3McpApp": {
                                    "attachmentId": "att-1",
                                    "server": "bank",
                                    "tool": "transfer",
                                    "resourceUri": "ui://bank/transfer.html"
                                }
                            }
                        })
                        .to_string()
                    ],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
            .unwrap();
        app_update_context(
            &state,
            &json!({
                "threadId": "thread-app",
                "itemId": "item-1",
                "conversationThreadId": "thread-app",
                "content": [{ "type": "text", "text": "hello" }],
            }),
        )
        .unwrap();
        let stored: String = state
            .db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT text FROM mcp_app_model_context WHERE thread_id = 'thread-app'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(stored, "hello");
    }

    #[test]
    fn mcp_app_tool_visibility_and_claude_name_match_typescript() {
        assert!(mcp_app_tool_callable_by_app(None));
        assert!(mcp_app_tool_callable_by_app(Some(&json!({}))));
        assert!(mcp_app_tool_callable_by_app(Some(&json!({
            "ui": { "visibility": ["model", "app"] }
        }))));
        assert!(!mcp_app_tool_callable_by_app(Some(&json!({
            "ui": { "visibility": ["model"] }
        }))));
        assert_eq!(
            claude_mcp_tool_name("my.server", "refresh.weather"),
            "mcp__my_server__refresh_weather"
        );
    }

    #[test]
    fn live_mcp_bridge_registers_and_unregisters_on_drop() {
        let (guard, _rx) = register_live_mcp_bridge(vec!["sess-test-1".into()]);
        assert!(lookup_live_mcp_bridge("sess-test-1", "other").is_some());
        drop(guard);
        assert!(lookup_live_mcp_bridge("sess-test-1", "other").is_none());
    }

    #[test]
    fn effective_servers_apply_project_and_thread_tool_overrides() {
        let settings = json!({
            "mcpServers": {
                "global-on": { "enabled": true, "transport": { "type": "http", "url": "https://a.example/mcp" } },
                "global-off": { "enabled": false, "transport": { "type": "http", "url": "https://b.example/mcp" } },
                "proj-off": { "enabled": true, "transport": { "type": "http", "url": "https://c.example/mcp" } }
            },
            "projectSettingsOverrides": {
                "p1": {
                    "mcpServers": {
                        "proj-off": { "enabled": false },
                        "proj-only": { "enabled": true, "transport": { "type": "http", "url": "https://d.example/mcp" } }
                    }
                }
            }
        });
        let thread = json!({
            "projectId": "p1",
            "toolOverrides": {
                "mcpServers": {
                    "global-on": false,
                    "global-off": true,
                    "unknown": true
                }
            }
        });
        let names: Vec<String> = effective_servers_for_thread(&settings, Some(&thread))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["global-off", "proj-only"]);
    }
}
