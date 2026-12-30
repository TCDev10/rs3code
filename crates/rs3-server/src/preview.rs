//! Preview sessions, HTML preview theme, browser profiles, and the preview tunnel.

use crate::auth::{iso, now_ms};
use crate::http;
use crate::rpc::{self, Out, ReqId};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

const FILL_VIEWPORT: fn() -> Value = || json!({ "_tag": "fill" });
const PREVIEW_URL_MAX_LENGTH: usize = 2_048;
const TAB_ID_PREFIX: &str = "tab_";

pub struct Preview {
    pub server_epoch: String,
    inner: Mutex<Inner>,
    pub events: broadcast::Sender<Value>,
    tab_seq: AtomicU64,
    themes: Mutex<HashMap<String, Vec<Value>>>,
}

struct Inner {
    sessions: HashMap<String, Session>,
    revision: u64,
    profiles: Vec<Value>,
    default_profile_id: Option<String>,
    recording_frame_rate: Option<u64>,
}

struct Session {
    thread_id: String,
    tab_id: String,
    snapshot: Value,
}

impl Preview {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            server_epoch: uuid::Uuid::new_v4().to_string(),
            inner: Mutex::new(Inner {
                sessions: HashMap::new(),
                revision: 0,
                profiles: Vec::new(),
                default_profile_id: None,
                recording_frame_rate: None,
            }),
            events,
            tab_seq: AtomicU64::new(0),
            themes: Mutex::new(HashMap::new()),
        }
    }

    fn key(thread_id: &str, tab_id: &str) -> String {
        format!("{thread_id}\0{tab_id}")
    }

    fn now() -> String {
        iso(now_ms())
    }

    pub fn open(&self, input: &Value) -> Result<Value, String> {
        let thread_id = input
            .get("threadId")
            .and_then(Value::as_str)
            .ok_or_else(|| "threadId is required".to_string())?;
        let runtime = input.get("runtime").and_then(Value::as_str);
        let seq = self.tab_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut tab_id = format!("{TAB_ID_PREFIX}{}", to_base36(seq));
        if runtime == Some("server") {
            tab_id.push('_');
            tab_id.push_str(&self.server_epoch);
        }
        let nav_status = match input.get("url").and_then(Value::as_str) {
            Some(url) => {
                let normalized = normalize_preview_url(url)?;
                json!({ "_tag": "Loading", "url": normalized, "title": "" })
            }
            None => json!({ "_tag": "Idle" }),
        };
        let updated_at = Self::now();
        let mut snapshot = json!({
            "threadId": thread_id,
            "tabId": tab_id,
            "navStatus": nav_status,
            "canGoBack": false,
            "canGoForward": false,
            "viewport": input.get("viewport").cloned().unwrap_or_else(FILL_VIEWPORT),
            "updatedAt": updated_at,
        });
        copy_optional(&mut snapshot, input, "profileId");
        copy_optional(&mut snapshot, input, "runtime");
        copy_optional(&mut snapshot, input, "colorScheme");
        copy_optional(&mut snapshot, input, "zoomFactor");
        copy_optional(&mut snapshot, input, "reveal");
        copy_optional(&mut snapshot, input, "openerTabId");
        if runtime == Some("server") {
            copy_optional(&mut snapshot, input, "automationOwner");
        }
        let mut inner = self.inner.lock().unwrap();
        inner.revision += 1;
        let revision = inner.revision;
        inner.sessions.insert(
            Self::key(thread_id, &tab_id),
            Session {
                thread_id: thread_id.to_string(),
                tab_id: tab_id.clone(),
                snapshot: snapshot.clone(),
            },
        );
        let event = json!({
            "type": "opened",
            "threadId": thread_id,
            "tabId": tab_id,
            "createdAt": snapshot["updatedAt"],
            "serverEpoch": self.server_epoch,
            "revision": revision,
            "snapshot": snapshot,
        });
        drop(inner);
        let _ = self.events.send(event);
        Ok(snapshot)
    }

    pub fn resize(&self, input: &Value) -> Result<Value, String> {
        let thread_id = required_str(input, "threadId")?;
        let tab_id = required_str(input, "tabId")?;
        let viewport = input
            .get("viewport")
            .cloned()
            .ok_or_else(|| "viewport is required".to_string())?;
        self.mutate(thread_id, tab_id, |session, epoch| {
            let updated_at = Self::now();
            session.snapshot["viewport"] = viewport;
            session.snapshot["updatedAt"] = json!(updated_at);
            let snapshot = session.snapshot.clone();
            Ok((
                snapshot.clone(),
                Some(json!({
                    "type": "resized",
                    "threadId": session.thread_id,
                    "tabId": session.tab_id,
                    "createdAt": updated_at,
                    "snapshot": snapshot,
                    "serverEpoch": epoch,
                })),
            ))
        })
    }

    pub fn adjust(&self, input: &Value) -> Result<Value, String> {
        let thread_id = required_str(input, "threadId")?;
        let tab_id = required_str(input, "tabId")?;
        self.mutate(thread_id, tab_id, |session, epoch| {
            let updated_at = Self::now();
            if let Some(scheme) = input.get("colorScheme") {
                session.snapshot["colorScheme"] = scheme.clone();
            }
            if let Some(zoom) = input.get("zoomFactor") {
                session.snapshot["zoomFactor"] = zoom.clone();
            }
            session.snapshot["updatedAt"] = json!(updated_at);
            let snapshot = session.snapshot.clone();
            let mut event = json!({
                "type": "resized",
                "threadId": session.thread_id,
                "tabId": session.tab_id,
                "createdAt": updated_at,
                "snapshot": snapshot,
                "serverEpoch": epoch,
            });
            let hard_reload = input.get("hardReload").and_then(Value::as_bool) == Some(true);
            let clear = input.get("clear").cloned();
            if hard_reload || clear.is_some() {
                let mut request = json!({});
                if hard_reload {
                    request["hardReload"] = json!(true);
                }
                if let Some(clear) = clear {
                    request["clear"] = clear;
                }
                event["request"] = request;
            }
            Ok((snapshot, Some(event)))
        })
    }

    pub fn close(&self, input: &Value) -> Result<(), String> {
        let thread_id = required_str(input, "threadId")?;
        let tab_id = input.get("tabId").and_then(Value::as_str);
        let created_at = Self::now();
        let mut inner = self.inner.lock().unwrap();
        let targets: Vec<(String, String)> = inner
            .sessions
            .values()
            .filter(|s| s.thread_id == thread_id && tab_id.map(|id| s.tab_id == id).unwrap_or(true))
            .map(|s| (s.thread_id.clone(), s.tab_id.clone()))
            .collect();
        let mut events = Vec::new();
        for (tid, tab) in targets {
            if inner.sessions.remove(&Self::key(&tid, &tab)).is_some() {
                inner.revision += 1;
                events.push(json!({
                    "type": "closed",
                    "threadId": tid,
                    "tabId": tab,
                    "createdAt": created_at,
                    "serverEpoch": self.server_epoch,
                    "revision": inner.revision,
                }));
            }
        }
        drop(inner);
        for event in events {
            let _ = self.events.send(event);
        }
        Ok(())
    }

    pub fn list(&self, input: &Value) -> Result<Value, String> {
        let thread_id = required_str(input, "threadId")?;
        let inner = self.inner.lock().unwrap();
        let mut sessions: Vec<Value> = inner
            .sessions
            .values()
            .filter(|s| s.thread_id == thread_id)
            .map(|s| s.snapshot.clone())
            .collect();
        sessions.sort_by(|a, b| {
            a.get("updatedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("updatedAt").and_then(Value::as_str).unwrap_or(""))
        });
        Ok(json!({
            "sessions": sessions,
            "serverEpoch": self.server_epoch,
            "revision": inner.revision,
        }))
    }

    pub fn report_status(&self, input: &Value) -> Result<(), String> {
        let thread_id = required_str(input, "threadId")?;
        let tab_id = required_str(input, "tabId")?;
        let nav_status = input
            .get("navStatus")
            .cloned()
            .ok_or_else(|| "navStatus is required".to_string())?;
        let can_go_back = input
            .get("canGoBack")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let can_go_forward = input
            .get("canGoForward")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let server_controlled =
            input.get("serverControlled").and_then(Value::as_bool) == Some(true);
        self.mutate(thread_id, tab_id, |session, epoch| {
            if session.snapshot.get("runtime").and_then(Value::as_str) == Some("server")
                && !server_controlled
            {
                return Err(
                    "Take control of the server browser and use its viewer controls.".into(),
                );
            }
            let updated_at = Self::now();
            session.snapshot["navStatus"] = nav_status.clone();
            session.snapshot["canGoBack"] = json!(can_go_back);
            session.snapshot["canGoForward"] = json!(can_go_forward);
            if session.snapshot.get("viewport").is_none() {
                session.snapshot["viewport"] = FILL_VIEWPORT();
            }
            session.snapshot["updatedAt"] = json!(updated_at);
            let snapshot = session.snapshot.clone();
            let event = if nav_status.get("_tag").and_then(Value::as_str) == Some("LoadFailed") {
                let mut failed = json!({
                    "type": "failed",
                    "threadId": session.thread_id,
                    "tabId": session.tab_id,
                    "createdAt": updated_at,
                    "url": nav_status.get("url").cloned().unwrap_or(Value::Null),
                    "title": nav_status.get("title").cloned().unwrap_or(json!("")),
                    "code": nav_status.get("code").cloned().unwrap_or(json!(0)),
                    "description": nav_status.get("description").cloned().unwrap_or(json!("")),
                    "canGoBack": can_go_back,
                    "canGoForward": can_go_forward,
                    "serverEpoch": epoch,
                });
                if let Some(download) = nav_status.get("download") {
                    failed["download"] = download.clone();
                }
                failed
            } else {
                json!({
                    "type": "navigated",
                    "threadId": session.thread_id,
                    "tabId": session.tab_id,
                    "createdAt": updated_at,
                    "snapshot": snapshot,
                    "serverEpoch": epoch,
                })
            };
            Ok(((), Some(event)))
        })
        .map(|_| ())
    }

    pub fn report_profiles(&self, input: &Value) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(profiles) = input.get("profiles").and_then(Value::as_array) {
            inner.profiles = profiles.clone();
        }
        if let Some(id) = input.get("defaultProfileId").and_then(Value::as_str) {
            inner.default_profile_id = Some(id.to_string());
        }
        if let Some(rate) = input.get("recordingFrameRate").and_then(Value::as_u64) {
            inner.recording_frame_rate = Some(rate);
        }
    }

    pub fn profiles(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        json!({
            "profiles": inner.profiles,
            "defaultProfileId": inner.default_profile_id,
            "recordingFrameRate": inner.recording_frame_rate,
        })
    }

    pub fn clear_profile(&self, state: &AppState, profile_id: &str) -> Result<(), String> {
        if profile_id == "incognito" {
            return Ok(());
        }
        let dir = profile_directory(&state.t3_home, profile_id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| {
                format!("The environment could not delete this browser profile's data: {e}")
            })?;
        }
        Ok(())
    }

    pub fn watch_theme(self: &Arc<Self>, thread_id: &str, theme: Value) -> ThemeGuard {
        let mut themes = self.themes.lock().unwrap();
        themes.entry(thread_id.to_string()).or_default().push(theme);
        ThemeGuard {
            preview: Arc::clone(self),
            thread_id: thread_id.to_string(),
        }
    }

    pub fn current_theme(&self, thread_id: &str) -> Option<Value> {
        self.themes
            .lock()
            .unwrap()
            .get(thread_id)
            .and_then(|v| v.last().cloned())
    }

    fn drop_theme(&self, thread_id: &str) {
        let mut themes = self.themes.lock().unwrap();
        if let Some(list) = themes.get_mut(thread_id) {
            list.pop();
            if list.is_empty() {
                themes.remove(thread_id);
            }
        }
    }

    fn mutate<R>(
        &self,
        thread_id: &str,
        tab_id: &str,
        f: impl FnOnce(&mut Session, &str) -> Result<(R, Option<Value>), String>,
    ) -> Result<R, String> {
        let mut inner = self.inner.lock().unwrap();
        let key = Self::key(thread_id, tab_id);
        let session = inner
            .sessions
            .get_mut(&key)
            .ok_or_else(|| format!("Unknown preview session: thread={thread_id}, tab={tab_id}"))?;
        let (result, event) = f(session, &self.server_epoch)?;
        if let Some(mut event) = event {
            inner.revision += 1;
            event["revision"] = json!(inner.revision);
            event["serverEpoch"] = json!(self.server_epoch);
            drop(inner);
            let _ = self.events.send(event);
        }
        Ok(result)
    }
}

pub struct ThemeGuard {
    preview: Arc<Preview>,
    thread_id: String,
}

impl Drop for ThemeGuard {
    fn drop(&mut self) {
        self.preview.drop_theme(&self.thread_id);
    }
}

fn required_str<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} is required"))
}

fn copy_optional(snapshot: &mut Value, input: &Value, key: &str) {
    if let Some(v) = input.get(key) {
        snapshot[key] = v.clone();
    }
}

fn to_base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        let d = (n % 36) as u8;
        out.push(if d < 10 { b'0' + d } else { b'a' + (d - 10) });
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

fn profile_directory(t3_home: &std::path::Path, profile_id: &str) -> std::path::PathBuf {
    let encoded = urlencoding_profile(profile_id);
    t3_home
        .join("userdata")
        .join("server-browser")
        .join("profiles")
        .join(encoded)
}

fn urlencoding_profile(profile_id: &str) -> String {
    let encoded: String = profile_id
        .bytes()
        .flat_map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                vec![b as char]
            } else {
                format!("%{b:02X}").chars().collect()
            }
        })
        .collect();
    if profile_id == "." || profile_id == ".." {
        encoded.replace('.', "%2E")
    } else {
        encoded
    }
}

fn preview_url_protocol(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    if i >= bytes.len() || !bytes[i].is_ascii_alphabetic() {
        return None;
    }
    i += 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'.' | b'-'))
    {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b':' {
        Some(raw[..i + 1].to_ascii_lowercase())
    } else {
        None
    }
}

fn known_non_web(protocol: &str) -> bool {
    matches!(
        protocol,
        "about:"
            | "blob:"
            | "chrome:"
            | "data:"
            | "file:"
            | "ftp:"
            | "javascript:"
            | "mailto:"
            | "sms:"
            | "ssh:"
            | "tel:"
            | "view-source:"
            | "ws:"
            | "wss:"
    )
}

fn loopback_prefix(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("localhost")
        || lower.starts_with("127.0.0.1")
        || lower.starts_with("0.0.0.0")
        || lower.starts_with("[::1]")
        || lower.starts_with("[::]")
}

fn is_loopback_host(host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    host == "localhost"
        || host == "127.0.0.1"
        || host == "0.0.0.0"
        || host == "::1"
        || host == "::"
        || host.ends_with(".localhost")
}

pub fn normalize_preview_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "Invalid preview URL (empty; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173.",
            raw_url.len()
        ));
    }
    if trimmed.len() > PREVIEW_URL_MAX_LENGTH {
        return Err("Invalid preview URL (parse).".into());
    }
    let explicit = preview_url_protocol(trimmed);
    if let Some(protocol) = explicit.as_deref() {
        if known_non_web(protocol) {
            return Err(format!(
                "Invalid preview URL (unsupported-protocol: {protocol}; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173.",
                raw_url.len()
            ));
        }
    }
    let use_http = loopback_prefix(trimmed);
    let has_scheme_authority = trimmed.contains("://")
        || trimmed.to_ascii_lowercase().starts_with("http:")
        || trimmed.to_ascii_lowercase().starts_with("https:");
    let bare_host_port = {
        let host = trimmed.split(['/', '?', '#']).next().unwrap_or("");
        host.contains(':') && !host.contains("://")
    };
    let has_explicit_scheme = has_scheme_authority
        || ((explicit.as_deref() == Some("http:") || explicit.as_deref() == Some("https:"))
            && !bare_host_port);
    let candidate = if has_explicit_scheme {
        trimmed.to_string()
    } else {
        format!("{}://{trimmed}", if use_http { "http" } else { "https" })
    };
    let parsed = url::Url::parse(&candidate).map_err(|_| {
        format!(
            "Invalid preview URL (parse; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173.",
            raw_url.len()
        )
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "Invalid preview URL (unsupported-protocol: {}; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173.",
            parsed.scheme(),
            raw_url.len()
        ));
    }
    let host = parsed.host_str().unwrap_or("");
    if !has_explicit_scheme && !use_http && is_loopback_host(host) {
        return url::Url::parse(&format!("http://{trimmed}"))
            .map(|u| u.to_string())
            .map_err(|_| "Invalid preview URL (parse).".into());
    }
    Ok(parsed.to_string())
}

pub fn handle_rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
) -> bool {
    match method {
        "preview.open" => {
            send_result(tx, &id, state.preview.open(&payload));
            true
        }
        "preview.resize" => {
            send_result(tx, &id, state.preview.resize(&payload));
            true
        }
        "preview.adjust" => {
            send_result(tx, &id, state.preview.adjust(&payload));
            true
        }
        "preview.close" => {
            match state.preview.close(&payload) {
                Ok(()) => {
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(e) => {
                    let _ = tx.send(rpc::defect(&id, e));
                }
            }
            true
        }
        "preview.list" => {
            send_result(tx, &id, state.preview.list(&payload));
            true
        }
        "preview.clearProfile" => {
            let profile_id = payload
                .get("profileId")
                .and_then(Value::as_str)
                .unwrap_or("");
            match state.preview.clear_profile(state, profile_id) {
                Ok(()) => {
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(e) => {
                    let _ = tx.send(rpc::defect(&id, e));
                }
            }
            true
        }
        "preview.reportProfiles" => {
            state.preview.report_profiles(&payload);
            let _ = tx.send(rpc::success(&id, Value::Null));
            true
        }
        "preview.reportStatus" => {
            match state.preview.report_status(&payload) {
                Ok(()) => {
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(e) => {
                    let _ = tx.send(rpc::defect(&id, e));
                }
            }
            true
        }
        "subscribePreviewEvents" => {
            let mut events = state.preview.events.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(item) => {
                            if tx2.send(rpc::chunk(&id2, vec![item])).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
            true
        }
        "subscribeHtmlPreviewTheme" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let theme = payload.get("theme").cloned().unwrap_or(json!({}));
            let guard = state.preview.watch_theme(&thread_id, theme);
            let _ = tx.send(rpc::chunk(&id, vec![json!(true)]));
            let tx2 = tx.clone();
            let handle = tokio::spawn(async move {
                let _guard = guard;
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    if tx2.is_closed() {
                        break;
                    }
                }
            });
            streams.insert(id, handle);
            true
        }
        _ => false,
    }
}

fn send_result(tx: &mpsc::UnboundedSender<Out>, id: &ReqId, result: Result<Value, String>) {
    match result {
        Ok(v) => {
            let _ = tx.send(rpc::success(id, v));
        }
        Err(e) => {
            let _ = tx.send(rpc::defect(id, e));
        }
    }
}

fn json_text(status: StatusCode, body: &str, headers: &[(&str, &str)]) -> Response {
    let mut res = (status, body.to_string()).into_response();
    for (k, v) in headers {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            res.headers_mut().insert(name, value);
        }
    }
    res
}

fn tunnel_enabled(state: &AppState) -> bool {
    state
        .settings
        .current()
        .get("enablePreviewTunnel")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn validate_preview_open_request(body: &Value) -> Option<(String, String)> {
    let thread = body["threadId"].as_str()?.trim();
    let url = body["url"].as_str()?.trim();
    if thread.is_empty() || url.encode_utf16().count() > 2048 {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some((thread.to_owned(), url.to_owned()))
}

/// `POST /api/preview/open` (T3 Code v0.1.17), matching Ferrum `environment_http::preview_open`.
pub async fn open_http(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if http::authenticate(&state, &headers).is_none() {
        return json_text(StatusCode::UNAUTHORIZED, "Unauthorized", &[]);
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return json_text(StatusCode::BAD_REQUEST, "Bad Request", &[]);
    };
    let Some((thread, url)) = validate_preview_open_request(&body) else {
        return json_text(StatusCode::BAD_REQUEST, "Bad Request", &[]);
    };
    if state.bootstrap.mode == "desktop" {
        let client_settings =
            std::fs::read_to_string(state.t3_home.join("userdata").join("client-settings.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or_default();
        let target = client_settings.get("settings").unwrap_or(&client_settings)
            ["browserLinkTarget"]
            .as_str();
        if target != Some("app") {
            return http::json_response(StatusCode::OK, json!({ "target": "system" }));
        }
    }
    let input = json!({
        "threadId": thread,
        "url": url,
        "runtime": "server",
        "reveal": true,
    });
    match state.preview.open(&input) {
        Ok(_) => http::json_response(StatusCode::OK, json!({ "target": "app" })),
        Err(_) => http::json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "_tag": "EnvironmentInternalError", "reason": "preview_open_failed" }),
        ),
    }
}

pub async fn tunnel(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    let upgrade = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    let port = query
        .get("port")
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0);
    if !upgrade || port == 0 {
        return json_text(StatusCode::BAD_REQUEST, "Bad Request", &[]);
    }
    let ticket_ok = query
        .get("wsTicket")
        .map(|t| state.auth.check_ticket(t))
        .unwrap_or(false);
    if !ticket_ok && http::authenticate(&state, &headers).is_none() {
        return json_text(StatusCode::UNAUTHORIZED, "Unauthorized", &[]);
    }
    if !tunnel_enabled(&state) {
        return json_text(
            StatusCode::FORBIDDEN,
            "The preview tunnel is turned off on this T3 Code server.",
            &[("x-t3-tunnel-disabled", "1")],
        );
    }
    if port == state.bootstrap.port {
        return json_text(
            StatusCode::FORBIDDEN,
            &format!("Port {port} is this T3 Code server's own port."),
            &[("x-t3-tunnel-port-refused", "1")],
        );
    }
    let upstream = match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        Ok(s) => s,
        Err(_) => match tokio::net::TcpStream::connect(("::1", port)).await {
            Ok(s) => s,
            Err(_) => {
                return json_text(
                    StatusCode::NOT_FOUND,
                    &format!("Nothing accepted a connection on loopback port {port}."),
                    &[("x-t3-tunnel-port-refused", "1")],
                )
            }
        },
    };
    let (mut parts, body) = req.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(ws) => ws,
        Err(rej) => return rej.into_response(),
    };
    let _ = body;
    let state2 = state.clone();
    ws.on_upgrade(move |socket| pump_tunnel(state2, socket, upstream))
}

async fn pump_tunnel(state: Arc<AppState>, socket: WebSocket, upstream: tokio::net::TcpStream) {
    let (mut sink, mut stream) = socket.split();
    let (mut reader, mut writer) = upstream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer_task = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    });
    let tx_read = tx.clone();
    let read_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx_read.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut settings = state.settings.changes.subscribe();
    loop {
        tokio::select! {
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        if writer.write_all(&b).await.is_err() { break; }
                    }
                    Some(Ok(Message::Text(t))) => {
                        if writer.write_all(t.as_bytes()).await.is_err() { break; }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            change = settings.recv() => {
                if let Ok(settings) = change {
                    if settings.get("enablePreviewTunnel").and_then(Value::as_bool) == Some(false) {
                        break;
                    }
                }
            }
        }
        if !tunnel_enabled(&state) {
            break;
        }
    }
    read_task.abort();
    writer_task.abort();
    let _ = Body::empty();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_localhost_and_hosts() {
        assert_eq!(
            normalize_preview_url("localhost:5173").unwrap(),
            "http://localhost:5173/"
        );
        assert_eq!(
            normalize_preview_url("example.com").unwrap(),
            "https://example.com/"
        );
        assert!(normalize_preview_url("").is_err());
        assert!(normalize_preview_url("javascript:alert(1)").is_err());
        assert_eq!(
            normalize_preview_url("http://127.0.0.1:3000/app").unwrap(),
            "http://127.0.0.1:3000/app"
        );
    }

    #[test]
    fn preview_session_lifecycle() {
        let preview = Preview::new();
        let opened = preview
            .open(&json!({ "threadId": "thread-1", "url": "localhost:4173" }))
            .unwrap();
        assert_eq!(opened["navStatus"]["_tag"], "Loading");
        assert_eq!(opened["navStatus"]["url"], "http://localhost:4173/");
        let tab = opened["tabId"].as_str().unwrap().to_string();
        let listed = preview.list(&json!({ "threadId": "thread-1" })).unwrap();
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(listed["serverEpoch"], preview.server_epoch);
        let resized = preview
            .resize(&json!({
                "threadId": "thread-1",
                "tabId": tab,
                "viewport": { "_tag": "freeform", "width": 390, "height": 844 }
            }))
            .unwrap();
        assert_eq!(resized["viewport"]["width"], 390);
        preview
            .report_status(&json!({
                "threadId": "thread-1",
                "tabId": tab,
                "navStatus": { "_tag": "Success", "url": "http://localhost:4173/", "title": "App" },
                "canGoBack": false,
                "canGoForward": false
            }))
            .unwrap();
        preview
            .adjust(&json!({ "threadId": "thread-1", "tabId": tab, "zoomFactor": 1.25 }))
            .unwrap();
        preview
            .close(&json!({ "threadId": "thread-1", "tabId": tab }))
            .unwrap();
        let listed = preview.list(&json!({ "threadId": "thread-1" })).unwrap();
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 0);
        assert!(listed["revision"].as_u64().unwrap() >= 4);
    }

    #[test]
    fn stores_reported_profiles_and_theme() {
        let preview = Arc::new(Preview::new());
        preview.report_profiles(&json!({
            "profiles": [{ "id": "default", "name": "Default" }],
            "defaultProfileId": "default",
            "recordingFrameRate": 30
        }));
        let stored = preview.profiles();
        assert_eq!(stored["defaultProfileId"], "default");
        {
            let _guard = preview.watch_theme(
                "t1",
                json!({ "appearance": "dark", "colors": { "--bg": "#000" } }),
            );
            assert_eq!(preview.current_theme("t1").unwrap()["appearance"], "dark");
        }
        assert!(preview.current_theme("t1").is_none());
    }

    #[test]
    fn profile_directory_encodes_ids() {
        let home = std::path::Path::new("C:/tmp/t3");
        let dir = profile_directory(home, "work/team");
        assert!(dir.ends_with("work%2Fteam"));
    }

    #[test]
    fn validates_preview_open_request() {
        assert_eq!(
            validate_preview_open_request(&json!({
                "threadId": " t1 ",
                "url": "https://example.com/app"
            })),
            Some(("t1".to_owned(), "https://example.com/app".to_owned()))
        );
        assert!(validate_preview_open_request(&json!({
            "threadId": "",
            "url": "https://example.com"
        }))
        .is_none());
        assert!(validate_preview_open_request(&json!({
            "threadId": "t1",
            "url": "javascript:alert(1)"
        }))
        .is_none());
    }
}
