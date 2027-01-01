use crate::auth::{iso, now_ms, Session, PERMISSIONS, SCOPES, SESSION_TTL_MS};
use crate::rpc;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn router(state: Arc<AppState>) -> Router {
    crate::orchestration_recovery::start(&state);
    crate::orchestration_pull_watch::start(&state);
    crate::orchestration_runtime::start_idle_release(&state);
    crate::orchestration_settlement::start(&state);
    Router::new()
        .route("/.well-known/t3/environment", get(environment))
        .route("/.well-known/t3/desktop-readiness", get(desktop_readiness))
        .route("/api/observability/v1/traces", post(otlp_traces))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/browser-session", post(browser_session))
        .route("/oauth/token", post(crate::http_auth::oauth_token))
        .route(
            "/api/auth/websocket-ticket",
            post(crate::http_auth::websocket_ticket),
        )
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(crate::http_auth::websocket_ticket_for),
        )
        .route(
            "/api/auth/pairing-token",
            post(crate::http_auth::pairing_token),
        )
        .route(
            "/api/auth/pairing-links/revoke",
            post(crate::http_auth::revoke_pairing_link),
        )
        .route(
            "/api/auth/clients/revoke",
            post(crate::http_auth::revoke_client),
        )
        .route(
            "/api/auth/clients/revoke-others",
            post(crate::http_auth::revoke_other_clients),
        )
        .route(
            "/api/auth/connect-devices/approve",
            post(crate::http_auth::approve_connect_device),
        )
        .route(
            "/api/auth/connect-devices/revoke",
            post(crate::http_auth::revoke_connect_device),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(crate::http_auth::protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(crate::http_auth::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(crate::http_auth::authorization_server),
        )
        .route("/oauth/mcp/register", post(crate::http_auth::mcp_register))
        .route("/oauth/mcp/authorize", get(crate::http_auth::mcp_authorize))
        .route("/oauth/mcp/approval", post(crate::http_auth::mcp_approval))
        .route("/oauth/mcp/decision", post(crate::http_auth::mcp_decision))
        .route("/oauth/mcp/token", post(crate::http_auth::mcp_token))
        .route("/oauth/mcp/revoke", post(crate::http_auth::mcp_revoke))
        .route(
            "/api/connect/link-proof",
            post(crate::http_auth::connect_link_proof),
        )
        .route(
            "/api/connect/relay-config",
            post(crate::http_auth::connect_relay_config),
        )
        .route(
            "/api/connect/link-state",
            get(crate::http_auth::connect_link_state),
        )
        .route(
            "/api/connect/reachability",
            post(crate::http_auth::connect_reachability),
        )
        .route(
            "/api/connect/unlink",
            post(crate::http_auth::connect_unlink),
        )
        .route(
            "/api/connect/preferences",
            post(crate::http_auth::connect_preferences),
        )
        .route(
            "/api/connect/live-activity-preference",
            post(crate::http_auth::connect_live_activity),
        )
        .route(
            "/api/t3-connect/health",
            post(crate::http_auth::t3_connect_health),
        )
        .route(
            "/api/t3-connect/mint-credential",
            post(crate::http_auth::t3_connect_mint),
        )
        .route(
            "/api/peer-link/client-pairing",
            post(crate::http_auth::peer_client_pairing),
        )
        .route("/callback", get(crate::http_auth::callback))
        .route("/ws", get(ws_upgrade))
        .route("/api/projects", get(projects_snapshot))
        .route("/api/projects/mutate", post(projects_mutate))
        .route(
            "/api/memories",
            get(memories_list)
                .post(memories_create)
                .patch(memories_update)
                .delete(memories_delete),
        )
        .route(
            "/api/chat-projects",
            get(chat_projects_list)
                .post(chat_projects_create)
                .patch(chat_projects_update)
                .delete(chat_projects_delete),
        )
        .merge(crate::orchestration_http::routes())
        .route("/api/attachments/upload/{*token}", post(attachment_upload))
        .route(
            "/api/hooks/{hook_id}/{token}",
            get(crate::scheduled_tasks::handle_webhook)
                .post(crate::scheduled_tasks::handle_webhook)
                .put(crate::scheduled_tasks::handle_webhook)
                .patch(crate::scheduled_tasks::handle_webhook),
        )
        .route("/api/preview/tunnel", get(crate::preview::tunnel))
        .route("/api/preview/open", post(crate::preview::open_http))
        .route("/ws/voice", get(crate::voice::ws_upgrade))
        .route(
            "/api/voice/synthesis/audio",
            get(crate::voice::synthesis_audio),
        )
        .route("/api/voice/{*rest}", any(crate::voice::http))
        .route("/api/device-hub/{*rest}", any(crate::devices::hub))
        .route("/api/pull-requests/diff", post(pull_requests_diff))
        .fallback(fallback)
        .with_state(state)
}

pub fn json_response(status: StatusCode, body: Value) -> Response {
    let mut res = (status, body.to_string()).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    res
}

async fn environment(State(state): State<Arc<AppState>>) -> Response {
    let mut env = state.environment();
    if let Some(version) = env.get("serverVersion").cloned() {
        env["version"] = version;
    }
    json_response(StatusCode::OK, env)
}

async fn memories_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload = serde_json::to_value(query).unwrap_or_else(|_| json!({}));
    match crate::memories::list(&state, &payload) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn memories_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::memories::create(&state, &payload) {
        Ok(val) => json_response(StatusCode::CREATED, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn memories_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::memories::update(&state, &payload) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn memories_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::memories::delete(&state, &payload) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn chat_projects_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    match crate::chat_projects::list(&state) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn chat_projects_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::chat_projects::create(&state, &payload) {
        Ok(val) => json_response(StatusCode::CREATED, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn chat_projects_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::chat_projects::update(&state, &payload) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn chat_projects_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    match crate::chat_projects::delete(&state, &payload) {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(StatusCode::BAD_REQUEST, json!({ "error": err })),
    }
}

async fn desktop_readiness(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match crate::server_core::desktop_readiness_response(
        &state.bootstrap,
        query.get("challenge").map(String::as_str),
    ) {
        Some(proof) => proof.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

const OTLP_MAX_BODY_BYTES: usize = 1024 * 1024;

async fn otlp_traces(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(session) = authenticate(&state, &headers) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": "missing_credential",
                "traceId": "rs3-otlp",
            }),
        );
    };
    if !state
        .db
        .session_has_scope(&session.session_id, "orchestration:operate")
    {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({
                "_tag": "EnvironmentScopeRequiredError",
                "code": "insufficient_scope",
                "requiredScope": "orchestration:operate",
                "traceId": "rs3-otlp",
            }),
        );
    }
    let decoded = match decode_otlp_body(&headers, &body) {
        Ok(bytes) => bytes,
        Err(OtlpBodyError::TooLarge) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(OtlpBodyError::Invalid) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Ok(json) = serde_json::from_slice::<Value>(&decoded) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let state2 = state.clone();
    let _ = tokio::task::spawn_blocking(move || {
        crate::server_core::record_and_forward_traces(&state2, &json);
    })
    .await;
    StatusCode::NO_CONTENT.into_response()
}

enum OtlpBodyError {
    TooLarge,
    Invalid,
}

fn decode_otlp_body(headers: &HeaderMap, body: &[u8]) -> Result<Vec<u8>, OtlpBodyError> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if encoding.eq_ignore_ascii_case("gzip") {
        use std::io::Read;
        let mut decoder = flate2::read::GzDecoder::new(body);
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match decoder.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out.len() + n > OTLP_MAX_BODY_BYTES {
                        return Err(OtlpBodyError::TooLarge);
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(_) => return Err(OtlpBodyError::Invalid),
            }
        }
        return Ok(out);
    }
    if body.len() > OTLP_MAX_BODY_BYTES {
        return Err(OtlpBodyError::TooLarge);
    }
    Ok(body.to_vec())
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

pub fn authenticate(state: &AppState, headers: &HeaderMap) -> Option<Session> {
    if let Some(authz) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = authz
            .strip_prefix("Bearer ")
            .or_else(|| authz.strip_prefix("DPoP "))
        {
            if let Some(s) = state.auth.session_from_token(token.trim(), &state.db) {
                if s.subject == crate::auth::MCP_CLIENT_SUBJECT {
                    return None;
                }
                return Some(s);
            }
        }
    }
    let cookie = cookie_value(headers, &state.cookie_name())?;
    state.auth.session_from_token(&cookie, &state.db)
}

async fn auth_session(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers) {
        Some(session) => json_response(
            StatusCode::OK,
            json!({
                "authenticated": true,
                "auth": state.auth_descriptor(),
                "scopes": SCOPES,
                "permissions": PERMISSIONS,
                "sessionMethod": session.method,
                "sessionId": session.session_id,
                "expiresAt": iso(session.expires_at_ms),
            }),
        ),
        None => json_response(
            StatusCode::OK,
            json!({ "authenticated": false, "auth": state.auth_descriptor() }),
        ),
    }
}

fn record_session(state: &AppState, session: &Session) {
    let issued = iso(now_ms());
    if let Err(err) = state.db.insert_session(
        &session.session_id,
        &session.method,
        &issued,
        &iso(session.expires_at_ms),
    ) {
        eprintln!("[rs3-server] failed to store session: {err}");
    }
    state.core.notify_auth();
}

async fn browser_session(State(state): State<Arc<AppState>>, body: String) -> Response {
    let credential = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("credential")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let (session, token) = if state.auth.check_bootstrap(&credential) {
        state.auth.new_session("browser-session-cookie")
    } else {
        match crate::http_auth::consume_pairing_for_browser(&state, &credential) {
            Some(issued) => issued,
            None => {
                return json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "invalid_credential" }),
                );
            }
        }
    };
    record_session(&state, &session);
    let mut res = json_response(
        StatusCode::OK,
        json!({
            "authenticated": true,
            "scopes": SCOPES,
            "permissions": PERMISSIONS,
            "sessionMethod": "browser-session-cookie",
            "expiresAt": iso(session.expires_at_ms),
        }),
    );
    let expires = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(session.expires_at_ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let cookie = format!(
        "{}={}; Path=/; Expires={}; HttpOnly; SameSite=Lax",
        state.cookie_name(),
        token,
        expires
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    let _ = SESSION_TTL_MS;
    res
}

pub fn form_decode(input: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(
            percent_decode(&k.replace('+', " ")),
            percent_decode(&v.replace('+', " ")),
        );
    }
    out
}

fn percent_decode(input: &str) -> String {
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

async fn ws_upgrade(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    let Some(owner) = query
        .get("wsTicket")
        .and_then(|ticket| {
            crate::claude::ticket_owner(&state, ticket)
                .or_else(|| state.auth.ticket_session_id(ticket))
        })
        .or_else(|| authenticate(&state, &headers).map(|session| session.session_id))
    else {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    };
    let protocol_ok = query.get("orchestrationProtocol").map(String::as_str) == Some("2");
    let (mut parts, body) = req.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(ws) => ws,
        Err(rej) => return rej.into_response(),
    };
    let _ = body;
    if !protocol_ok {
        return ws.on_upgrade(|mut socket: WebSocket| async move {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 1008,
                    reason: "orchestrationProtocol=2 required".into(),
                })))
                .await;
        });
    }
    ws.on_upgrade(move |socket| rpc::handle_socket(state, socket, owner))
}

pub fn find_static_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::var("RS3_STATIC_DIR") {
        candidates.push(PathBuf::from(dir));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("client"));
            candidates.push(dir.join("..").join("client"));
            candidates.push(
                dir.join("resources")
                    .join("server")
                    .join("dist")
                    .join("client"),
            );
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(
        manifest
            .join("..")
            .join("..")
            .join("apps")
            .join("desktop")
            .join("src-tauri")
            .join("resources")
            .join("server")
            .join("dist")
            .join("client"),
    );
    candidates.push(
        manifest
            .join("..")
            .join("..")
            .join("apps")
            .join("server")
            .join("dist")
            .join("client"),
    );
    candidates
        .into_iter()
        .find(|c| c.join("index.html").is_file())
        .map(|c| c.canonicalize().unwrap_or(c))
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "webmanifest" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn projects_snapshot(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let projects: Vec<Value> = state
        .db
        .projects()
        .iter()
        .filter_map(|p| {
            p.get("id")
                .and_then(Value::as_str)
                .and_then(|id| state.db.project_http(id))
        })
        .collect();
    json_response(
        StatusCode::OK,
        json!({ "projects": projects, "updatedAt": iso(now_ms()) }),
    )
}

async fn projects_mutate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let mutation: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return json_response(StatusCode::BAD_REQUEST, json!({ "error": "invalid_json" }))
        }
    };
    let project_id = mutation
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let before = state.db.project_http(&project_id);
    match state.db.mutate_project(&mutation, &iso(now_ms())) {
        Ok((sequence, removed)) => {
            if removed {
                let _ = state.shell_changes.send(json!({
                    "kind": "project.removed", "sequence": sequence, "projectId": project_id,
                }));
                let mut p = before.unwrap_or_else(|| json!({ "id": project_id }));
                p["deletedAt"] = json!(iso(now_ms()));
                json_response(StatusCode::OK, p)
            } else {
                if let Some(project) = state.db.project(&project_id) {
                    let _ = state.shell_changes.send(json!({
                        "kind": "project.updated", "sequence": sequence, "project": project,
                    }));
                }
                json_response(
                    StatusCode::OK,
                    state.db.project_http(&project_id).unwrap_or(Value::Null),
                )
            }
        }
        Err(message) => json_response(StatusCode::BAD_REQUEST, json!({ "error": message })),
    }
}

async fn attachment_upload(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Response {
    let kind = state.auth.verify_token(&token).and_then(|claims| {
        claims
            .get("kind")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    if kind.as_deref() == Some("attachment-upload") {
        let peer = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip());
        let direct_route = crate::assets::is_direct_route(request.headers(), peer);
        let content_length = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let body = match axum::body::to_bytes(request.into_body(), usize::MAX).await {
            Ok(bytes) => bytes,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        };
        let (status, detail) =
            crate::assets::store_upload(&state, &token, content_length, &body, direct_route);
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if status == 204 {
            StatusCode::NO_CONTENT.into_response()
        } else {
            (code, detail).into_response()
        }
    } else {
        crate::claude::attachment_upload(State(state), axum::extract::Path(token), request).await
    }
}

async fn pull_requests_diff(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if authenticate(&state, &headers).is_none() {
        return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return json_response(StatusCode::BAD_REQUEST, json!({ "error": "invalid_json" }))
        }
    };
    match crate::pull_requests::diff_http(&state, &payload) {
        Ok(v) => json_response(StatusCode::OK, v),
        Err(message) => json_response(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": message })),
    }
}

async fn fallback(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let path = percent_decode(req.uri().path());
    if crate::integrations::handles_http(&path) {
        return crate::integrations::http(state, req).await;
    }
    static_or_not_found(State(state), req.uri().clone()).await
}

async fn static_or_not_found(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let path = percent_decode(uri.path());
    if let Some(response) = crate::claude::attachment_download(&state, &path).await {
        return response;
    }
    if let Some((status, mime, bytes)) = crate::assets::serve(&state, &path) {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (code, [(header::CONTENT_TYPE, mime)], bytes).into_response();
    }
    let path = percent_decode(uri.path());
    if path.starts_with("/api/") || path.starts_with("/oauth/") {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "not_found" }));
    }
    let Some(root) = state.static_dir.as_ref() else {
        return (StatusCode::NOT_FOUND, "UI assets not found").into_response();
    };
    let rel = path.trim_start_matches('/');
    if rel.split('/').any(|seg| seg == "..") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut file = if rel.is_empty() {
        root.join("index.html")
    } else {
        root.join(rel)
    };
    if !file.is_file() {
        // SPA fallback for client-side routes.
        if Path::new(rel).extension().is_some() {
            return StatusCode::NOT_FOUND.into_response();
        }
        file = root.join("index.html");
    }
    match std::fs::read(&file) {
        Ok(bytes) => {
            let mut res = Response::new(Body::from(bytes));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type(&file)),
            );
            res
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
