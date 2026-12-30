//! Dispatch and shared helpers for peer links, handoff, guest shares, MCP and workflows.

use crate::auth::{iso, now_ms};
use crate::rpc::{self, Out, ReqId};
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

type HmacSha256 = Hmac<Sha256>;

pub struct Runtime {
    pub http: reqwest::Client,
    pub oauth_codes: Mutex<HashMap<String, AuthCode>>,
    pub mcp_sessions: Mutex<HashMap<String, McpProviderSession>>,
    pub gateway: Mutex<HashMap<String, GatewayBinding>>,
    pub oauth_pending: Mutex<HashMap<String, PendingMcpSignIn>>,
    pub guest_host: Mutex<Option<String>>,
    pub changes: broadcast::Sender<()>,
}

#[derive(Clone)]
pub struct AuthCode {
    pub client_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub access: String,
    pub peer_link: bool,
    pub label: String,
    pub expires_at_ms: i64,
}

#[derive(Clone)]
pub struct McpProviderSession {
    pub thread_id: String,
    pub provider_session_id: String,
    pub expires_at_ms: i64,
}

#[derive(Clone)]
pub struct GatewayBinding {
    pub thread_id: String,
    pub credential: String,
    pub servers: HashMap<String, String>,
    pub sessions: HashMap<String, Vec<String>>,
}

#[derive(Clone)]
pub struct PendingMcpSignIn {
    pub server: String,
    pub url: String,
    pub verifier: String,
    pub redirect_uri: String,
    pub client_id: String,
    pub token_endpoint: String,
    pub issuer: String,
    pub started_at_ms: i64,
}

impl Runtime {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            oauth_codes: Mutex::new(HashMap::new()),
            mcp_sessions: Mutex::new(HashMap::new()),
            gateway: Mutex::new(HashMap::new()),
            oauth_pending: Mutex::new(HashMap::new()),
            guest_host: Mutex::new(None),
            changes: broadcast::channel(64).0,
        }
    }
}

pub fn handles_rpc(method: &str) -> bool {
    method.starts_with("peerLinks.")
        || method.starts_with("threadHandoff.")
        || method.starts_with("mcpApps.")
        || method.starts_with("mcpGateway.")
        || method.starts_with("workflows.")
        || method == "guestShare.create"
}

pub fn handles_http(path: &str) -> bool {
    path.starts_with("/api/links/thread/")
        || path.starts_with("/api/guest/")
        || path.starts_with("/mcp/up/")
        || path == "/api/peer-link/client-pairing"
        || path.starts_with("/oauth/mcp/")
}

pub fn handle_rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
) {
    match method {
        "peerLinks.subscribeThread" => {
            crate::peer_links::subscribe_thread(state.clone(), tx.clone(), streams, id, payload);
        }
        "workflows.subscribe" => {
            crate::workflows::subscribe(state.clone(), tx.clone(), streams, id, payload);
        }
        "workflows.counts" => {
            crate::workflows::counts(state.clone(), tx.clone(), streams, id);
        }
        other => {
            let state = state.clone();
            let tx = tx.clone();
            let method = other.to_string();
            tokio::spawn(async move {
                let result = dispatch(&state, &method, payload).await;
                let out = match result {
                    Ok(value) => rpc::success(&id, value),
                    Err(RpcError::Fail(error)) => rpc::fail(&id, error),
                    Err(RpcError::Defect(message)) => rpc::defect(&id, message),
                };
                let _ = tx.send(out);
            });
        }
    }
}

#[derive(Debug)]
pub enum RpcError {
    Fail(Value),
    Defect(String),
}

async fn dispatch(state: &AppState, method: &str, payload: Value) -> Result<Value, RpcError> {
    match method {
        "peerLinks.list" => crate::peer_links::list(state).await,
        "peerLinks.names" => crate::peer_links::names(state),
        "peerLinks.link" => crate::peer_links::link(state, &payload).await,
        "peerLinks.unlink" => crate::peer_links::unlink(state, &payload).await,
        "peerLinks.threadHistoryPage" => crate::peer_links::thread_history(state, &payload).await,
        "peerLinks.threadItem" => crate::peer_links::thread_item(state, &payload).await,
        "peerLinks.pairClient" => crate::peer_links::pair_client(state, &payload, false).await,
        "peerLinks.pairLink" => crate::peer_links::pair_client(state, &payload, true).await,
        "peerLinks.answerRequest" => crate::peer_links::answer_request(state, &payload).await,
        "threadHandoff.options" => crate::thread_handoff::options(state, &payload).await,
        "threadHandoff.start" => crate::thread_handoff::start(state, &payload).await,
        "threadHandoff.cancel" => crate::thread_handoff::cancel(state, &payload),
        "threadHandoff.adopt" => crate::thread_handoff::adopt(state, &payload),
        "guestShare.create" => crate::guest_share::create(state, &payload),
        "mcpApps.callTool" => crate::mcp_gateway::app_call_tool(state, &payload).await,
        "mcpApps.toolInfo" => crate::mcp_gateway::app_tool_info(state, &payload).await,
        "mcpApps.readResource" => crate::mcp_gateway::app_read_resource(state, &payload).await,
        "mcpApps.updateModelContext" => crate::mcp_gateway::app_update_context(state, &payload),
        "mcpGateway.servers" => crate::mcp_gateway::servers(state).await,
        "mcpGateway.serverIcons" => crate::mcp_gateway::server_icons(state).await,
        "mcpGateway.signIn.start" => crate::mcp_gateway::sign_in_start(state, &payload).await,
        "mcpGateway.signIn.complete" => crate::mcp_gateway::sign_in_complete(state, &payload).await,
        "mcpGateway.signOut" => crate::mcp_gateway::sign_out(state, &payload),
        "workflows.get" => crate::workflows::get(state, &payload),
        "workflows.about" => crate::workflows::about(state, &payload),
        "workflows.answer" => crate::workflows::answer(state, &payload),
        "workflows.resume" => crate::workflows::resume(state, &payload),
        "workflows.cancel" => crate::workflows::cancel(state, &payload),
        "workflows.getDefinition" => crate::workflows::get_definition(state),
        "workflows.saveDefinition" => crate::workflows::save_definition(state, &payload),
        "workflows.deleteDefinition" => crate::workflows::delete_definition(state, &payload),
        "workflows.start" => crate::workflows::start_run(state, &payload),
        other => Err(RpcError::Defect(format!(
            "{other} is not implemented by the Rust server yet"
        ))),
    }
}

pub async fn http(state: Arc<AppState>, req: Request) -> Response {
    let path = percent_decode(req.uri().path());
    if path.starts_with("/api/guest/") {
        return crate::guest_share::http(state, req).await;
    }
    if path.starts_with("/api/links/thread/") {
        return crate::peer_links::thread_http(state, req).await;
    }
    if path.starts_with("/mcp/up/") {
        return crate::mcp_gateway::relay(state, req).await;
    }
    if path == "/api/peer-link/client-pairing" {
        return crate::peer_links::client_pairing_http(state, req).await;
    }
    if path.starts_with("/oauth/mcp/") {
        return crate::peer_links::oauth_http(state, req).await;
    }
    json_status(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

pub fn json_status(status: StatusCode, body: Value) -> Response {
    let mut res = (status, body.to_string()).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn empty_status(status: StatusCode) -> Response {
    let mut res = status.into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("DPoP "))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn query_param(uri: &axum::http::Uri, name: &str) -> Option<String> {
    let q = uri.query()?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == name {
            return Some(percent_decode(&v.replace('+', " ")));
        }
    }
    None
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn sse_response(rx: mpsc::UnboundedReceiver<String>) -> Response {
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
    });
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    res.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}

pub fn secrets_dir(state: &AppState) -> PathBuf {
    state.t3_home.join("userdata").join("secrets")
}

pub fn read_secret(state: &AppState, name: &str) -> Option<Vec<u8>> {
    if name.contains(['/', '\\', '\0']) {
        return None;
    }
    std::fs::read(secrets_dir(state).join(format!("{name}.bin"))).ok()
}

pub fn write_secret(state: &AppState, name: &str, bytes: &[u8]) -> Result<(), String> {
    if name.contains(['/', '\\', '\0']) {
        return Err("invalid secret name".into());
    }
    let dir = secrets_dir(state);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{name}.bin")), bytes).map_err(|e| e.to_string())
}

pub fn remove_secret(state: &AppState, name: &str) {
    if name.contains(['/', '\\', '\0']) {
        return;
    }
    let _ = std::fs::remove_file(secrets_dir(state).join(format!("{name}.bin")));
}

pub fn ensure_secret(state: &AppState, name: &str) -> Vec<u8> {
    if let Some(existing) = read_secret(state, name) {
        if !existing.is_empty() {
            return existing;
        }
    }
    let mut bytes = vec![0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    let _ = write_secret(state, name, &bytes);
    bytes
}

pub fn hmac_sign(key: &[u8], payload: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(payload.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

pub fn hmac_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub fn sha256_b64(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn random_b64(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn setting_bool(state: &AppState, key: &str) -> bool {
    state.settings.current().get(key).and_then(Value::as_bool) == Some(true)
}

pub fn now_iso() -> String {
    iso(now_ms())
}

pub fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|d| d.timestamp_millis())
}

pub fn thread_history_page(state: &AppState, thread_id: &str, cursor: &str) -> Option<Value> {
    let projection = state.db.thread_projection(thread_id)?;
    let items = projection
        .get("visibleTurnItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let before: i64 = cursor.parse().unwrap_or(i64::MAX);
    let mut older: Vec<Value> = items
        .into_iter()
        .filter(|row| row.get("position").and_then(Value::as_i64).unwrap_or(0) < before)
        .collect();
    let has_more = older.len() > 40;
    if older.len() > 40 {
        older = older.split_off(older.len() - 40);
    }
    let next = older
        .first()
        .and_then(|row| row.get("position").and_then(Value::as_i64))
        .map(|p| p.to_string());
    Some(json!({
        "snapshotSequence": state.db.max_sequence(),
        "items": older,
        "nextCursor": next,
        "hasMoreHistory": has_more,
    }))
}

pub fn turn_item(state: &AppState, thread_id: &str, item_id: &str) -> Option<Value> {
    let projection = state.db.thread_projection(thread_id)?;
    let item = projection
        .get("turnItems")
        .and_then(Value::as_array)?
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(item_id))
        .cloned();
    Some(json!({ "item": item }))
}

pub fn save_thread_payload(
    state: &AppState,
    thread_id: &str,
    thread: &Value,
) -> Result<(), String> {
    state.db.with_conn(|conn| {
        conn.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = ?2, updated_at = ?3, title = ?4 WHERE thread_id = ?1",
            rusqlite::params![
                thread_id,
                thread.to_string(),
                thread.get("updatedAt").and_then(Value::as_str).unwrap_or(""),
                thread.get("title").and_then(Value::as_str).unwrap_or(""),
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })?;
    if let Some(projection) = state.db.thread_projection(thread_id) {
        let sequence = state.db.max_sequence();
        let _ = state.thread_changes.send((
            thread_id.to_string(),
            json!({ "kind": "snapshot", "snapshotSequence": sequence, "projection": projection }),
        ));
    }
    if let Some(shell) = state.db.thread_shell(thread_id) {
        let archived = shell
            .get("archivedAt")
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let _ = state.shell_changes.send(json!({
            "kind": "thread.updated",
            "sequence": state.db.max_sequence(),
            "location": if archived { "archive" } else { "active" },
            "thread": shell,
        }));
    }
    let _ = state.integrations.changes.send(());
    Ok(())
}

pub fn fail_tagged(tag: &str, fields: Value) -> RpcError {
    let mut error = fields;
    if let Some(obj) = error.as_object_mut() {
        obj.insert("_tag".into(), json!(tag));
    }
    RpcError::Fail(error)
}

pub async fn read_body(req: Request) -> (Method, axum::http::Uri, HeaderMap, Bytes) {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    (method, uri, headers, bytes)
}

#[cfg(test)]
pub fn test_state() -> (tempfile_guard::TempHome, Arc<AppState>) {
    let home = tempfile_guard::TempHome::new();
    let db = crate::db::Database::open(&home.path).expect("db");
    let auth = crate::auth::Auth::load(&home.path, Some("test-bootstrap".into())).expect("auth");
    let settings = crate::settings::SettingsStore::load(&home.path).expect("settings");
    let bootstrap = crate::bootstrap::Bootstrap {
        mode: "web".into(),
        port: 3773,
        host: "127.0.0.1".into(),
        t3_home: home.path.to_string_lossy().into_owned(),
        desktop_bootstrap_token: Some("test-bootstrap".into()),
        desktop_readiness_secret: None,
    };
    let state = Arc::new(AppState::new(
        bootstrap,
        home.path.clone(),
        db,
        auth,
        settings,
        None,
    ));
    (home, state)
}

#[cfg(test)]
pub mod tempfile_guard {
    use std::path::PathBuf;
    pub struct TempHome {
        pub path: PathBuf,
    }
    impl TempHome {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!("rs3-int-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }
    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
pub fn insert_thread(state: &AppState, thread: &Value) {
    state
        .db
        .create_thread(thread, "cmd-test", &now_iso())
        .expect("create thread");
}

pub fn workflows_dir(state: &AppState) -> PathBuf {
    std::env::var_os("T3CODE_WORKFLOWS")
        .map(PathBuf::from)
        .unwrap_or_else(|| state.t3_home.join("workflows"))
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub fn is_tailnet_host(host: &str) -> bool {
    host.ends_with(".ts.net")
        || host
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| {
                let o = ip.octets();
                o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
            })
            .unwrap_or(false)
}

pub fn origin_of(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| "That address is not an http or https address.".to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("That address is not an http or https address.".into());
    }
    if parsed.scheme() == "http"
        && !is_loopback_host(parsed.host_str().unwrap_or(""))
        && !is_tailnet_host(parsed.host_str().unwrap_or(""))
    {
        return Err(format!(
            "{} is plain http, which would send the link's credentials unencrypted. Use its https address, or its Tailscale address.",
            parsed.origin().ascii_serialization()
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

pub fn hostname_label(state: &AppState) -> String {
    state
        .environment()
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("rs3code")
        .to_string()
}

pub fn touch_path_ok(path: &Path) -> bool {
    !path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}
