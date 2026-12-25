use crate::auth::{
    self, encode_oauth_scope, iso, mcp_approval_code, mcp_client_scopes,
    normalize_pairing_credential, now_ms, parse_oauth_scope, scope_required_response, IssueSession,
    Session, ADMINISTRATIVE_CLIENT_SCOPES, CLOUD_CONNECT_SUBJECT, MCP_APPROVAL_SUBJECT_PREFIX,
    MCP_CLIENT_SESSION_TTL_MS, MCP_CLIENT_SUBJECT, PAIRING_LINK_SUBJECT, PAIRING_TTL_MS,
    PEER_LINK_PAIRING_SUBJECT_PREFIX, RENEWABLE_ACCESS_TOKEN_TTL_MS, SESSION_TTL_MS,
    STANDARD_CLIENT_SCOPES,
};
use crate::connect;
use crate::db::AuthSessionRow;
use crate::dpop;
use crate::http::{authenticate, form_decode, json_response};
use crate::mcp_oauth::{self, AuthzError};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

const TRACE: &str = "unavailable";

pub fn credential_headers(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    res
}

fn auth_invalid(reason: &str, dpop: Option<&str>) -> Response {
    let mut body = json!({
        "code": "auth_invalid",
        "reason": reason,
        "traceId": TRACE,
    });
    if let Some(dpop) = dpop {
        body["dpopFailureReason"] = json!(dpop);
    }
    let mut res = json_response(StatusCode::UNAUTHORIZED, body);
    if dpop.is_some() {
        res.headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("DPoP"));
    }
    credential_headers(res)
}

fn invalid_request(reason: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        json!({ "code": "invalid_request", "reason": reason, "traceId": TRACE }),
    )
}

fn scope_required(scope: &str) -> Response {
    let (required_scope, required_permission) = scope_required_response(scope);
    json_response(
        StatusCode::FORBIDDEN,
        json!({
            "code": "insufficient_scope",
            "requiredScope": required_scope,
            "requiredPermission": required_permission,
            "traceId": TRACE,
        }),
    )
}

fn forbidden_op(reason: &str) -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        json!({ "code": "operation_forbidden", "reason": reason, "traceId": TRACE }),
    )
}

fn pending_approval() -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        json!({ "code": "connect_approval_pending", "traceId": TRACE }),
    )
}

fn require_session(state: &AppState, headers: &HeaderMap) -> Result<Session, Response> {
    authenticate_full(state, headers, None, None)
        .ok_or_else(|| auth_invalid("invalid_credential", None))
}

fn require_scope(state: &AppState, headers: &HeaderMap, scope: &str) -> Result<Session, Response> {
    let session = require_session(state, headers)?;
    if session.subject == MCP_CLIENT_SUBJECT {
        return Err(auth_invalid("invalid_credential", None));
    }
    if !session.has_scope(scope) {
        return Err(scope_required(scope));
    }
    Ok(session)
}

pub fn authenticate_full(
    state: &AppState,
    headers: &HeaderMap,
    method: Option<&str>,
    url: Option<&str>,
) -> Option<Session> {
    let authz = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let dpop_header = headers.get("dpop").and_then(|v| v.to_str().ok());
    let (token, dpop_scheme) = if let Some(authz) = authz {
        if let Some(token) = authz
            .strip_prefix("DPoP ")
            .or_else(|| authz.strip_prefix("dpop "))
        {
            (token.trim().to_string(), true)
        } else if let Some(token) = authz.strip_prefix("Bearer ") {
            (token.trim().to_string(), false)
        } else {
            return cookie_session(state, headers);
        }
    } else {
        return cookie_session(state, headers);
    };
    let session = state.auth.session_from_token(&token, &state.db)?;
    if session.subject == MCP_CLIENT_SUBJECT {
        return None;
    }
    if let Some(jkt) = session.proof_key_thumbprint.as_deref() {
        if !dpop_scheme {
            return None;
        }
        let proof = dpop::verify_dpop_proof(
            dpop_header,
            method.unwrap_or("GET"),
            url.unwrap_or("http://localhost/"),
            now_ms() / 1000,
            Some(jkt),
            Some(&token),
        )
        .ok()?;
        if !state.auth.consume_dpop_jti(&proof.jti) {
            return None;
        }
    } else if dpop_scheme {
        return None;
    }
    Some(session)
}

fn cookie_session(state: &AppState, headers: &HeaderMap) -> Option<Session> {
    authenticate(state, headers).filter(|s| s.subject != MCP_CLIENT_SUBJECT)
}

fn request_url(state: &AppState, headers: &HeaderMap, path: &str) -> String {
    let (issuer, _) =
        mcp_oauth::origin_from_headers(headers, &format!("127.0.0.1:{}", state.bootstrap.port));
    format!("{issuer}{path}")
}

fn parse_body_map(body: &str) -> HashMap<String, String> {
    if body.trim_start().starts_with('{') {
        serde_json::from_str::<HashMap<String, String>>(body).unwrap_or_default()
    } else {
        form_decode(body)
    }
}

fn parse_json(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or(Value::Null)
}

fn record_issued(state: &AppState, session: &Session) {
    let _ = state.db.insert_auth_session(&AuthSessionRow {
        session_id: session.session_id.clone(),
        subject: session.subject.clone(),
        scopes: serde_json::to_string(&session.scopes).unwrap_or_else(|_| "[]".into()),
        method: session.method.clone(),
        client_label: session.label.clone(),
        client_ip_address: None,
        client_user_agent: None,
        client_device_type: "unknown".into(),
        client_os: None,
        client_browser: None,
        issued_at: iso(now_ms()),
        expires_at: iso(session.expires_at_ms),
        proof_key_thumbprint: session.proof_key_thumbprint.clone(),
    });
}

fn access_token_result(session: &Session, token: String) -> Value {
    json!({
        "access_token": token,
        "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
        "token_type": if session.proof_key_thumbprint.is_some() { "DPoP" } else { "Bearer" },
        "expires_in": ((session.expires_at_ms - now_ms()) / 1000).max(0),
        "scope": encode_oauth_scope(&session.scopes),
    })
}

enum GrantError {
    Invalid,
    Scope,
    Pending(String),
}

pub fn consume_pairing_for_browser(
    state: &AppState,
    credential: &str,
) -> Option<(Session, String)> {
    match consume_bootstrap(state, credential, None, None, None, None) {
        Ok((_method, subject, scopes, label, _)) => {
            let (session, token) = state.auth.issue_session(IssueSession {
                method: "browser-session-cookie",
                subject: &subject,
                scopes,
                proof_key_thumbprint: None,
                ttl_ms: SESSION_TTL_MS,
                peer_link: false,
                runtime_mode_ceiling: None,
                label: label.as_deref(),
                renewable: false,
            });
            record_issued(state, &session);
            Some((session, token))
        }
        Err(_) => None,
    }
}

fn consume_bootstrap(
    state: &AppState,
    credential: &str,
    proof_key: Option<&str>,
    requested_scopes: Option<&[String]>,
    required_scopes: Option<&[String]>,
    allowed_subject: Option<&str>,
) -> Result<(String, String, Vec<String>, Option<String>, Option<String>), GrantError> {
    if state.auth.check_bootstrap(credential) {
        return Ok((
            "desktop-bootstrap".into(),
            "desktop-bootstrap".into(),
            ADMINISTRATIVE_CLIENT_SCOPES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            None,
            None,
        ));
    }
    let normalized = normalize_pairing_credential(credential);
    let now = iso(now_ms());
    match state.db.consume_pairing_link(
        &normalized,
        proof_key,
        requested_scopes,
        required_scopes,
        allowed_subject,
        &now,
    ) {
        Ok(Some(link)) => {
            let scopes: Vec<String> = serde_json::from_str(&link.scopes).unwrap_or_default();
            Ok((
                link.method,
                link.subject,
                scopes,
                link.label,
                link.proof_key_thumbprint,
            ))
        }
        Ok(None) => {
            if let Ok(Some(status)) = state.db.pairing_link_by_credential(&normalized) {
                if status.revoked_at.is_some() || status.consumed_at.is_some() {
                    return Err(GrantError::Invalid);
                }
                if status.link.expires_at <= now {
                    return Err(GrantError::Invalid);
                }
                if status.link.proof_key_thumbprint.as_deref().is_some()
                    && status.link.proof_key_thumbprint.as_deref() != proof_key
                {
                    return Err(GrantError::Invalid);
                }
                if status.link.requires_connect_approval && !status.connect_approved {
                    return Err(GrantError::Pending(status.link.id));
                }
                if requested_scopes.is_some() || required_scopes.is_some() {
                    return Err(GrantError::Scope);
                }
            }
            Err(GrantError::Invalid)
        }
        Err(_) => Err(GrantError::Invalid),
    }
}

pub async fn oauth_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let form = parse_body_map(&body);
    let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
    if grant != "urn:ietf:params:oauth:grant-type:token-exchange" {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "unsupported_grant_type" }),
        );
    }
    let requested = match form.get("scope") {
        None => None,
        Some(scope) => match parse_oauth_scope(scope) {
            Some(scopes) => {
                let granted: Vec<String> = scopes
                    .into_iter()
                    .filter(|s| auth::is_grant_scope(s))
                    .collect();
                if granted.is_empty() {
                    return invalid_request("invalid_scope");
                }
                Some(granted)
            }
            None => return invalid_request("invalid_scope"),
        },
    };
    let dpop_header = headers.get("dpop").and_then(|v| v.to_str().ok());
    let url = request_url(&state, &headers, "/oauth/token");
    let proof = if dpop_header.is_some() {
        match dpop::verify_dpop_proof(dpop_header, "POST", &url, now_ms() / 1000, None, None) {
            Ok(proof) => Some(proof),
            Err(err) => return auth_invalid("invalid_credential", Some(err.reason())),
        }
    } else {
        None
    };
    let subject_token = form.get("subject_token").map(String::as_str).unwrap_or("");
    let subject_type = form
        .get("subject_token_type")
        .map(String::as_str)
        .unwrap_or("");
    if subject_type == "urn:ietf:params:oauth:token-type:access_token" {
        if requested.is_some() {
            return invalid_request("invalid_scope");
        }
        let Some(proof) = proof else {
            let mut res = auth_invalid("invalid_credential", None);
            res.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("DPoP"));
            return res;
        };
        return renew_access_token(&state, subject_token, &proof);
    }
    match consume_bootstrap(
        &state,
        subject_token,
        proof.as_ref().map(|p| p.thumbprint.as_str()),
        requested.as_deref(),
        None,
        None,
    ) {
        Ok((method, subject, grant_scopes, label, bound_key)) => {
            let granted: Vec<String> = match &requested {
                None => grant_scopes,
                Some(req) => req
                    .iter()
                    .filter(|s| grant_scopes.iter().any(|g| g == *s))
                    .cloned()
                    .collect(),
            };
            if granted.is_empty() {
                return invalid_request("scope_not_granted");
            }
            if let Some(bound) = bound_key.as_deref() {
                if proof.as_ref().map(|p| p.thumbprint.as_str()) != Some(bound) {
                    return auth_invalid("invalid_credential", None);
                }
            }
            let renewable =
                proof.is_some() && method == "one-time-token" && subject == PAIRING_LINK_SUBJECT;
            if renewable {
                if let Some(proof) = &proof {
                    if !state.auth.consume_dpop_jti(&proof.jti) {
                        return auth_invalid("invalid_credential", Some("replay"));
                    }
                }
            }
            if subject == CLOUD_CONNECT_SUBJECT {
                if let Some(proof) = &proof {
                    let _ = state
                        .db
                        .trust_connect_device(&proof.thumbprint, None, &iso(now_ms()));
                }
            }
            if method == "desktop-bootstrap" {
                let _ = state.db.replace_active_sessions_for_subject_method(
                    "desktop-bootstrap",
                    if proof.is_some() {
                        "dpop-access-token"
                    } else {
                        "bearer-access-token"
                    },
                    &iso(now_ms()),
                );
            }
            let ttl = if proof.is_some() {
                RENEWABLE_ACCESS_TOKEN_TTL_MS
            } else {
                SESSION_TTL_MS
            };
            let (session, token) = state.auth.issue_session(IssueSession {
                method: if proof.is_some() {
                    "dpop-access-token"
                } else {
                    "bearer-access-token"
                },
                subject: &subject,
                scopes: granted,
                proof_key_thumbprint: proof.as_ref().map(|p| p.thumbprint.as_str()),
                ttl_ms: ttl,
                peer_link: false,
                runtime_mode_ceiling: None,
                label: label.as_deref(),
                renewable,
            });
            record_issued(&state, &session);
            credential_headers(json_response(
                StatusCode::OK,
                access_token_result(&session, token),
            ))
        }
        Err(GrantError::Pending(id)) => {
            let _ = state.db.record_connect_request_client(&id, "{}");
            pending_approval()
        }
        Err(GrantError::Scope) => invalid_request("scope_not_granted"),
        Err(GrantError::Invalid) => auth_invalid("invalid_credential", None),
    }
}

fn renew_access_token(state: &AppState, token: &str, proof: &dpop::DpopProof) -> Response {
    let Some(session) = state
        .auth
        .session_from_token_allow_expired(token, &state.db)
    else {
        return auth_invalid("invalid_credential", None);
    };
    if session.proof_key_thumbprint.as_deref() != Some(proof.thumbprint.as_str()) {
        return auth_invalid("invalid_credential", Some("key_mismatch"));
    }
    if !auth::Auth::claims_renewable(token, &state.auth) {
        return auth_invalid("invalid_credential", None);
    }
    if session.expires_at_ms + SESSION_TTL_MS < now_ms() {
        return auth_invalid("invalid_credential", None);
    }
    if !state.auth.consume_dpop_jti(&proof.jti) {
        return auth_invalid("invalid_credential", Some("replay"));
    }
    let (renewed, new_token) = state.auth.issue_session(IssueSession {
        method: "dpop-access-token",
        subject: &session.subject,
        scopes: session.scopes.clone(),
        proof_key_thumbprint: Some(&proof.thumbprint),
        ttl_ms: RENEWABLE_ACCESS_TOKEN_TTL_MS,
        peer_link: session.peer_link,
        runtime_mode_ceiling: session.runtime_mode_ceiling.as_deref(),
        label: session.label.as_deref(),
        renewable: true,
    });
    // Keep the same session id so live sockets stay valid.
    let mut claims_session = renewed;
    claims_session.session_id = session.session_id.clone();
    let _ = state.db.insert_auth_session(&AuthSessionRow {
        session_id: session.session_id.clone(),
        subject: session.subject.clone(),
        scopes: serde_json::to_string(&session.scopes).unwrap_or_else(|_| "[]".into()),
        method: "dpop-access-token".into(),
        client_label: session.label.clone(),
        client_ip_address: None,
        client_user_agent: None,
        client_device_type: "unknown".into(),
        client_os: None,
        client_browser: None,
        issued_at: iso(now_ms()),
        expires_at: iso(now_ms() + SESSION_TTL_MS),
        proof_key_thumbprint: Some(proof.thumbprint.clone()),
    });
    credential_headers(json_response(
        StatusCode::OK,
        access_token_result(&claims_session, new_token),
    ))
}

pub async fn websocket_ticket(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    issue_ticket(&state, &headers, None)
}

pub async fn websocket_ticket_for(
    State(state): State<Arc<AppState>>,
    Path(use_): Path<String>,
    headers: HeaderMap,
) -> Response {
    if use_ != "rpc" && use_ != "media" {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_request" }),
        );
    }
    issue_ticket(&state, &headers, Some(use_.as_str()))
}

fn issue_ticket(state: &AppState, headers: &HeaderMap, audience: Option<&str>) -> Response {
    match require_session(state, headers) {
        Ok(session) => {
            let proof = if audience == Some("rpc") {
                session.proof_key_thumbprint.as_deref()
            } else {
                None
            };
            let (ticket, exp) = state
                .auth
                .issue_ticket_for(&session.session_id, audience, proof);
            credential_headers(json_response(
                StatusCode::OK,
                json!({ "ticket": ticket, "expiresAt": iso(exp) }),
            ))
        }
        Err(res) => res,
    }
}

pub async fn pairing_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let session = match require_scope(&state, &headers, "access:write") {
        Ok(s) => s,
        Err(r) => return r,
    };
    let payload = parse_json(&body);
    let access = payload.get("access").and_then(Value::as_str);
    let purpose = payload.get("purpose").and_then(Value::as_str);
    let delegated = if let Some(access) = access {
        mcp_client_scopes(access)
    } else if let Some(scopes) = payload.get("scopes").and_then(Value::as_array) {
        scopes
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    } else {
        STANDARD_CLIENT_SCOPES
            .iter()
            .map(|s| s.to_string())
            .collect()
    };
    if delegated.is_empty() {
        return invalid_request("invalid_scope");
    }
    let mut seen = delegated.clone();
    seen.sort();
    seen.dedup();
    if seen.len() != delegated.len() {
        return invalid_request("invalid_scope");
    }
    for scope in &delegated {
        if !session.has_scope(scope) {
            return scope_required(scope);
        }
    }
    let bind =
        purpose != Some("peer-link") && payload.get("bindToSessionKey") == Some(&json!(true));
    if bind && session.proof_key_thumbprint.is_none() {
        return invalid_request("session_key_required");
    }
    match issue_pairing_credential(
        &state,
        &delegated,
        payload.get("label").and_then(Value::as_str),
        access,
        purpose,
        if bind {
            session.proof_key_thumbprint.as_deref()
        } else {
            None
        },
        PAIRING_TTL_MS,
        false,
    ) {
        Ok(result) => json_response(StatusCode::OK, result),
        Err(message) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": message }),
        ),
    }
}

pub fn issue_pairing_credential(
    state: &AppState,
    scopes: &[String],
    label: Option<&str>,
    access: Option<&str>,
    purpose: Option<&str>,
    proof_key: Option<&str>,
    ttl_ms: i64,
    requires_connect_approval: bool,
) -> Result<Value, String> {
    issue_pairing_with_subject(
        state,
        scopes,
        label,
        access,
        purpose,
        proof_key,
        ttl_ms,
        requires_connect_approval,
        None,
    )
}

pub fn issue_pairing_with_subject(
    state: &AppState,
    scopes: &[String],
    label: Option<&str>,
    access: Option<&str>,
    purpose: Option<&str>,
    proof_key: Option<&str>,
    ttl_ms: i64,
    requires_connect_approval: bool,
    subject_override: Option<&str>,
) -> Result<Value, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let token = auth::generate_pairing_code();
    let credential = if let (Some(access), Some(purpose)) = (access, purpose) {
        if purpose != "peer-link" {
            mcp_approval_code(access, &token)
        } else {
            token.clone()
        }
    } else if let Some(access) = access {
        mcp_approval_code(access, &token)
    } else {
        token
    };
    let subject = if let Some(subject) = subject_override {
        subject.to_string()
    } else if purpose == Some("peer-link") {
        format!(
            "{PEER_LINK_PAIRING_SUBJECT_PREFIX}{}",
            access.unwrap_or("auto")
        )
    } else if let Some(access) = access {
        format!("{MCP_APPROVAL_SUBJECT_PREFIX}{access}")
    } else {
        PAIRING_LINK_SUBJECT.to_string()
    };
    let created = iso(now_ms());
    let expires = iso(now_ms() + ttl_ms);
    state.db.insert_pairing_link(&crate::db::PairingLinkRow {
        id: id.clone(),
        credential: credential.clone(),
        method: "one-time-token".into(),
        scopes: serde_json::to_string(scopes).unwrap_or_else(|_| "[]".into()),
        subject,
        label: label.map(str::to_string),
        created_at: created,
        expires_at: expires.clone(),
        proof_key_thumbprint: proof_key.map(str::to_string),
        requires_connect_approval,
        requested_client_json: None,
    })?;
    let mut result = json!({
        "id": id,
        "credential": credential,
        "expiresAt": expires,
    });
    if let Some(label) = label {
        result["label"] = json!(label);
    }
    if let Some(access) = access {
        result["access"] = json!(access);
    }
    if purpose == Some("peer-link") {
        result["purpose"] = json!("peer-link");
    }
    Ok(result)
}

pub async fn revoke_pairing_link(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "access:write") {
        return r;
    }
    let id = parse_json(&body)
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let revoked = state
        .db
        .revoke_pairing_link(&id, &iso(now_ms()))
        .unwrap_or(false);
    json_response(StatusCode::OK, json!({ "revoked": revoked }))
}

pub async fn revoke_client(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let session = match require_scope(&state, &headers, "access:write") {
        Ok(s) => s,
        Err(r) => return r,
    };
    let target = parse_json(&body)
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if target == session.session_id {
        return forbidden_op("current_session_revoke_not_allowed");
    }
    let target_key = state.db.session_proof_key(&target);
    let current_key = session
        .proof_key_thumbprint
        .clone()
        .or_else(|| state.db.session_proof_key(&session.session_id));
    let revoked = if target_key.is_some() && target_key == current_key {
        state
            .db
            .revoke_session(&target, &iso(now_ms()))
            .unwrap_or(false)
    } else if let Some(key) = target_key {
        revoke_connect_device_inner(&state, &key)
    } else {
        state
            .db
            .revoke_session(&target, &iso(now_ms()))
            .unwrap_or(false)
    };
    json_response(StatusCode::OK, json!({ "revoked": revoked }))
}

pub async fn revoke_other_clients(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session = match require_scope(&state, &headers, "access:write") {
        Ok(s) => s,
        Err(r) => return r,
    };
    let keep = session
        .proof_key_thumbprint
        .clone()
        .or_else(|| state.db.session_proof_key(&session.session_id));
    let now = iso(now_ms());
    let _ = state
        .db
        .revoke_unspent_links_by_proof_key(None, keep.as_deref(), true, &now);
    let _ = state.db.revoke_connect_devices_except(keep.as_deref());
    let revoked = state
        .db
        .revoke_sessions_except(&session.session_id, &now)
        .unwrap_or(0);
    state.auth.bump_other_session_revocations();
    json_response(StatusCode::OK, json!({ "revokedCount": revoked }))
}

pub async fn approve_connect_device(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "access:write") {
        return r;
    }
    let payload = parse_json(&body);
    let id = payload
        .get("pairingLinkId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let approved = state
        .db
        .approve_connect_request(id, &iso(now_ms()))
        .unwrap_or(false);
    json_response(StatusCode::OK, json!({ "approved": approved }))
}

pub async fn revoke_connect_device(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "access:write") {
        return r;
    }
    let payload = parse_json(&body);
    let thumb = payload
        .get("proofKeyThumbprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    let revoked = revoke_connect_device_inner(&state, thumb);
    json_response(StatusCode::OK, json!({ "revoked": revoked }))
}

fn revoke_connect_device_inner(state: &AppState, thumb: &str) -> bool {
    let now = iso(now_ms());
    let _ = state
        .db
        .revoke_unspent_links_by_proof_key(Some(thumb), None, false, &now);
    let removed = state.db.revoke_connect_device(thumb).unwrap_or(false);
    let sessions = state
        .db
        .revoke_sessions_by_proof_key(thumb, &now)
        .unwrap_or(0);
    removed || sessions > 0
}

fn issuer_resource(state: &AppState, headers: &HeaderMap) -> (String, String) {
    mcp_oauth::origin_from_headers(headers, &format!("127.0.0.1:{}", state.bootstrap.port))
}

pub async fn protected_resource(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let (issuer, resource) = issuer_resource(&state, &headers);
    json_response(
        StatusCode::OK,
        mcp_oauth::protected_resource_metadata(&resource, &issuer),
    )
}

pub async fn authorization_server(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let (issuer, _) = issuer_resource(&state, &headers);
    json_response(
        StatusCode::OK,
        mcp_oauth::authorization_server_metadata(&issuer),
    )
}

pub async fn mcp_register(State(state): State<Arc<AppState>>, body: String) -> Response {
    let metadata: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(err) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "error": "invalid_client_metadata",
                    "error_description": format!("Invalid client metadata: {err}"),
                }),
            )
        }
    };
    match state.mcp_oauth.register(&metadata) {
        Ok(client) => credential_headers(json_response(StatusCode::CREATED, client)),
        Err(err) => json_response(StatusCode::BAD_REQUEST, err),
    }
}

pub async fn mcp_authorize(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (issuer, resource) = issuer_resource(&state, &headers);
    let request = json!(query);
    match state
        .mcp_oauth
        .validate_authorization(&issuer, &resource, &request)
    {
        Ok(authz) => {
            let search = headers
                .get(header::HOST)
                .map(|_| {
                    let mut pairs = url::form_urlencoded::Serializer::new(String::new());
                    for (k, v) in &query {
                        pairs.append_pair(k, v);
                    }
                    pairs.finish()
                })
                .unwrap_or_default();
            let location = format!("/connect-agent?{search}");
            let _ = authz;
            let mut res = StatusCode::FOUND.into_response();
            res.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&location)
                    .unwrap_or(HeaderValue::from_static("/connect-agent")),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(AuthzError::Page(description)) => {
            let mut res = (
                StatusCode::BAD_REQUEST,
                mcp_oauth::render_error_page(&description),
            )
                .into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            res
        }
        Err(err) => {
            let location =
                mcp_oauth::redirect_for_error(&err, &issuer).unwrap_or_else(|| "/".into());
            let mut res = StatusCode::FOUND.into_response();
            if let Ok(v) = HeaderValue::from_str(&location) {
                res.headers_mut().insert(header::LOCATION, v);
            }
            res
        }
    }
}

fn authorization_from_payload(payload: &Value) -> Value {
    payload.clone()
}

pub async fn mcp_approval(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let payload = parse_json(&body);
    let (issuer, resource) = issuer_resource(&state, &headers);
    match state.mcp_oauth.validate_authorization(
        &issuer,
        &resource,
        &authorization_from_payload(&payload),
    ) {
        Ok(authz) => {
            let session = authenticate_full(
                &state,
                &headers,
                Some("POST"),
                Some(&request_url(&state, &headers, "/oauth/mcp/approval")),
            );
            let mut details = json!({
                "clientName": authz.client.name,
                "redirectHost": url::Url::parse(&authz.redirect_uri).map(|u| u.host_str().unwrap_or("").to_string()).unwrap_or_default(),
                "environmentHost": url::Url::parse(&issuer).map(|u| u.host_str().unwrap_or("").to_string()).unwrap_or_default(),
            });
            if let Some(session) = session {
                if session.has_scope("access:write") && session.has_scope("orchestration:read") {
                    let holder = session
                        .proof_key_thumbprint
                        .as_ref()
                        .map(|jkt| format!("dpop:{jkt}"))
                        .unwrap_or(session.session_id.clone());
                    details["csrfToken"] = json!(state.mcp_oauth.csrf_token(&holder, &authz));
                    let access: Vec<&str> = [
                        "read-only",
                        "approval-required",
                        "auto-accept-edits",
                        "auto",
                        "full-access",
                    ]
                    .into_iter()
                    .filter(|level| {
                        mcp_client_scopes(level)
                            .iter()
                            .all(|scope| session.has_scope(scope))
                    })
                    .collect();
                    details["oneClickAccess"] = json!(access);
                }
            }
            credential_headers(json_response(StatusCode::OK, details))
        }
        Err(AuthzError::Redirect { .. }) => {
            let location = match state
                .mcp_oauth
                .validate_authorization(&issuer, &resource, &payload)
            {
                Err(err) => mcp_oauth::redirect_for_error(&err, &issuer).unwrap_or_default(),
                _ => String::new(),
            };
            json_response(StatusCode::OK, json!({ "redirectTo": location }))
        }
        Err(AuthzError::Page(message)) => {
            json_response(StatusCode::BAD_REQUEST, json!({ "message": message }))
        }
    }
}

pub async fn mcp_decision(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let payload = parse_json(&body);
    let authorization = payload.get("authorization").cloned().unwrap_or(Value::Null);
    let (issuer, resource) = issuer_resource(&state, &headers);
    let authz = match state
        .mcp_oauth
        .validate_authorization(&issuer, &resource, &authorization)
    {
        Ok(authz) => authz,
        Err(AuthzError::Redirect { .. }) => {
            let location =
                match state
                    .mcp_oauth
                    .validate_authorization(&issuer, &resource, &authorization)
                {
                    Err(err) => mcp_oauth::redirect_for_error(&err, &issuer).unwrap_or_default(),
                    _ => String::new(),
                };
            return json_response(StatusCode::OK, json!({ "redirectTo": location }));
        }
        Err(AuthzError::Page(message)) => {
            return json_response(StatusCode::BAD_REQUEST, json!({ "message": message }));
        }
    };
    let decision = payload.get("decision").cloned().unwrap_or(Value::Null);
    if decision.get("_tag").and_then(Value::as_str) == Some("deny") {
        return credential_headers(json_response(
            StatusCode::OK,
            json!({ "redirectTo": mcp_oauth::McpOAuth::deny_redirect(&authz) }),
        ));
    }
    let access = decision
        .get("access")
        .and_then(Value::as_str)
        .unwrap_or("read-only")
        .to_string();
    let approved_at = state.auth.other_session_revocation_count();
    let tag = decision.get("_tag").and_then(Value::as_str).unwrap_or("");
    let granted_access = if tag == "pairing-code" {
        let code = decision.get("code").and_then(Value::as_str).unwrap_or("");
        if authz.client.peer_link && auth::parse_mcp_approval_code(code).is_some() {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "message": "Linking needs a plain pairing code, not an app approval code." }),
            );
        }
        match consume_mcp_approval(&state, code, &access, authz.client.peer_link) {
            Ok(level) => level,
            Err(message) => {
                return json_response(StatusCode::BAD_REQUEST, json!({ "message": message }));
            }
        }
    } else if tag == "browser-session" {
        let session = authenticate_full(
            &state,
            &headers,
            Some("POST"),
            Some(&request_url(&state, &headers, "/oauth/mcp/decision")),
        );
        let csrf = decision
            .get("csrfToken")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(session) = session else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "message": "Your session cannot approve this request. Enter a pairing code instead." }),
            );
        };
        let holder = session
            .proof_key_thumbprint
            .as_ref()
            .map(|jkt| format!("dpop:{jkt}"))
            .unwrap_or(session.session_id.clone());
        let expected = state.mcp_oauth.csrf_token(&holder, &authz);
        if csrf != expected
            || !session.has_scope("access:write")
            || !mcp_client_scopes(&access)
                .iter()
                .all(|scope| session.has_scope(scope))
        {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "message": "Your session cannot approve this request. Enter a pairing code instead." }),
            );
        }
        access.clone()
    } else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "message": "Unknown approval decision." }),
        );
    };
    let code = state
        .mcp_oauth
        .mint_code(&authz, &granted_access, approved_at);
    credential_headers(json_response(
        StatusCode::OK,
        json!({ "redirectTo": mcp_oauth::McpOAuth::success_redirect(&authz, &code) }),
    ))
}

fn consume_mcp_approval(
    state: &AppState,
    code: &str,
    access: &str,
    peer_link: bool,
) -> Result<String, String> {
    let required = mcp_client_scopes(access);
    let allowed = if peer_link {
        format!("{PEER_LINK_PAIRING_SUBJECT_PREFIX}{access}")
    } else {
        format!("{MCP_APPROVAL_SUBJECT_PREFIX}{access}")
    };
    // Peer links also accept a plain pairing code.
    let allowed_subjects = if peer_link {
        vec![allowed, PAIRING_LINK_SUBJECT.to_string()]
    } else {
        vec![allowed]
    };
    for subject in allowed_subjects {
        match consume_bootstrap(state, code, None, None, Some(&required), Some(&subject)) {
            Ok((_, grant_subject, _, _, _)) => {
                if let Some(level) = grant_subject.strip_prefix(MCP_APPROVAL_SUBJECT_PREFIX) {
                    let level = level.strip_prefix("peer-link:").unwrap_or(level);
                    return Ok(level.to_string());
                }
                return Ok(access.to_string());
            }
            Err(GrantError::Scope) => return Err("The code does not grant this access.".into()),
            Err(_) => continue,
        }
    }
    Err("The code is unknown or already used.".into())
}

pub async fn mcp_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let form = parse_body_map(&body);
    let fail = |error: &str, description: &str| {
        credential_headers(json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": error, "error_description": description }),
        ))
    };
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return fail(
            "unsupported_grant_type",
            "Only authorization_code is supported.",
        );
    }
    let code = form.get("code").map(String::as_str).unwrap_or("");
    let redirect_uri = form.get("redirect_uri").map(String::as_str).unwrap_or("");
    let client_id = form.get("client_id").map(String::as_str).unwrap_or("");
    let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
    if code.is_empty() || redirect_uri.is_empty() || client_id.is_empty() || verifier.is_empty() {
        return fail(
            "invalid_request",
            "code, redirect_uri, client_id and code_verifier are required.",
        );
    }
    if state.mcp_oauth.parse_client_id(client_id).is_none() {
        return fail("invalid_client", "The client is unknown.");
    }
    let Some((
        pending_client,
        client_name,
        peer_link,
        pending_redirect,
        challenge,
        pending_resource,
        access,
        approved_at,
        expires_at,
    )) = state.mcp_oauth.take_code(code)
    else {
        return fail(
            "invalid_grant",
            "The authorization code is invalid or expired.",
        );
    };
    let (_, resource) = issuer_resource(&state, &headers);
    if expires_at <= now_ms()
        || pending_client != client_id
        || pending_redirect != redirect_uri
        || pending_resource != resource
        || !mcp_oauth::pkce_verifies(verifier, &challenge)
        || approved_at != state.auth.other_session_revocation_count()
    {
        return fail(
            "invalid_grant",
            "The authorization code is invalid or expired.",
        );
    }
    let scopes = mcp_client_scopes(&access);
    let (session, token) = state.auth.issue_session(IssueSession {
        method: "bearer-access-token",
        subject: MCP_CLIENT_SUBJECT,
        scopes: scopes.clone(),
        proof_key_thumbprint: None,
        ttl_ms: MCP_CLIENT_SESSION_TTL_MS,
        peer_link,
        runtime_mode_ceiling: if access == "read-only" {
            None
        } else {
            Some(access.as_str())
        },
        label: Some(&client_name),
        renewable: false,
    });
    record_issued(&state, &session);
    credential_headers(json_response(
        StatusCode::OK,
        json!({
            "access_token": token,
            "token_type": "Bearer",
            "expires_in": ((session.expires_at_ms - now_ms()) / 1000).max(0),
            "scope": encode_oauth_scope(&scopes),
        }),
    ))
}

pub async fn mcp_revoke(State(state): State<Arc<AppState>>, body: String) -> Response {
    let form = parse_body_map(&body);
    if let Some(token) = form.get("token") {
        if let Some(session) = state.auth.session_from_token(token, &state.db) {
            if session.subject == MCP_CLIENT_SUBJECT && session.method == "bearer-access-token" {
                let _ = state.db.revoke_session(&session.session_id, &iso(now_ms()));
            }
        }
    }
    credential_headers(StatusCode::OK.into_response())
}

fn cloud_error(status: u16, message: String) -> Response {
    json_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        json!({ "message": message }),
    )
}

pub async fn connect_link_proof(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:configure") {
        return r;
    }
    match connect::link_proof(&state, &state.connect_keys, &parse_json(&body)) {
        Ok(proof) => credential_headers(json_response(StatusCode::OK, json!(proof))),
        Err((status, message)) => cloud_error(status, message),
    }
}

pub async fn connect_relay_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:configure") {
        return r;
    }
    match connect::apply_relay_config(&state, &parse_json(&body)) {
        Ok(result) => json_response(StatusCode::OK, result),
        Err((status, message)) => cloud_error(status, message),
    }
}

pub async fn connect_link_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session = match require_scope(&state, &headers, "relay:read") {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut body = connect::link_state(&state);
    body["linkableHere"] =
        json!(session.has_scope("relay:configure") && session.has_scope("relay:write"));
    json_response(StatusCode::OK, body)
}

pub async fn connect_reachability(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:read") {
        return r;
    }
    json_response(StatusCode::OK, connect::probe_reachability(&state).await)
}

pub async fn connect_unlink(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:write") {
        return r;
    }
    json_response(StatusCode::OK, connect::unlink(&state))
}

pub async fn connect_preferences(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:write") {
        return r;
    }
    match connect::update_preferences(&state, &parse_json(&body)) {
        Ok(result) => json_response(StatusCode::OK, result),
        Err(message) => cloud_error(400, message),
    }
}

pub async fn connect_live_activity(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = require_scope(&state, &headers, "relay:write") {
        return r;
    }
    let _ = parse_json(&body);
    json_response(
        StatusCode::OK,
        connect::update_live_activity_preference(&state),
    )
}

pub async fn t3_connect_health(State(state): State<Arc<AppState>>, body: String) -> Response {
    match connect::answer_health(&state, &state.connect_keys, &parse_json(&body)) {
        Ok(result) => credential_headers(json_response(StatusCode::OK, result)),
        Err((status, message)) => cloud_error(status, message),
    }
}

pub async fn t3_connect_mint(State(state): State<Arc<AppState>>, body: String) -> Response {
    match connect::mint_credential(&state, &state.connect_keys, &parse_json(&body)) {
        Ok((_claims, thumb, nonce)) => {
            let require_approval = state
                .settings
                .current()
                .get("requireConnectDeviceApproval")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let trusted = state.db.is_connect_device_trusted(&thumb);
            let must_wait = require_approval && !trusted;
            let ttl = if must_wait {
                10 * 60 * 1000
            } else {
                2 * 60 * 1000
            };
            if must_wait {
                if let Some((_id, credential)) =
                    state.db.find_pending_connect(&thumb, &iso(now_ms()))
                {
                    let expires = iso(now_ms() + ttl);
                    return match connect::mint_response(
                        &state,
                        &state.connect_keys,
                        &credential,
                        &expires,
                        &thumb,
                        &nonce,
                    ) {
                        Ok(result) => credential_headers(json_response(StatusCode::OK, result)),
                        Err((status, message)) => cloud_error(status, message),
                    };
                }
            }
            match issue_pairing_with_subject(
                &state,
                &STANDARD_CLIENT_SCOPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
                Some("T3 Connect"),
                None,
                None,
                Some(&thumb),
                ttl,
                must_wait,
                Some(CLOUD_CONNECT_SUBJECT),
            ) {
                Ok(issued) => {
                    let credential = issued
                        .get("credential")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let expires = issued
                        .get("expiresAt")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    match connect::mint_response(
                        &state,
                        &state.connect_keys,
                        credential,
                        expires,
                        &thumb,
                        &nonce,
                    ) {
                        Ok(result) => credential_headers(json_response(StatusCode::OK, result)),
                        Err((status, message)) => cloud_error(status, message),
                    }
                }
                Err(message) => cloud_error(500, message),
            }
        }
        Err((status, message)) => cloud_error(status, message),
    }
}

pub async fn peer_client_pairing(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if headers.get(header::ORIGIN).is_some() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "message": "This route does not accept browser requests." }),
        );
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let Some(token) = token else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "message": "Only a linked environment's session is accepted here." }),
        );
    };
    let Some(session) = state.auth.session_from_token(token, &state.db) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "message": "Only a linked environment's session is accepted here." }),
        );
    };
    if session.subject != MCP_CLIENT_SUBJECT || session.method != "bearer-access-token" {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "message": "Only a linked environment's session is accepted here." }),
        );
    }
    let access = if session.has_scope("orchestration:operate") {
        session
            .runtime_mode_ceiling
            .clone()
            .unwrap_or_else(|| "approval-required".into())
    } else {
        "read-only".into()
    };
    if !session.peer_link || access != "full-access" {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "message": "Only a full-access link may pair a client here." }),
        );
    }
    let payload = parse_json(&body);
    let via = session.label.clone().unwrap_or_else(|| "MCP client".into());
    if let Some(link) = payload.get("link") {
        let access = link.get("access").and_then(Value::as_str).unwrap_or("auto");
        return match issue_pairing_credential(
            &state,
            &mcp_client_scopes(access),
            Some(&format!("Link · via {via}")),
            Some(access),
            Some("peer-link"),
            None,
            PAIRING_TTL_MS,
            false,
        ) {
            Ok(issued) => credential_headers(json_response(
                StatusCode::OK,
                json!({
                    "credential": issued["credential"],
                    "expiresAt": issued["expiresAt"],
                }),
            )),
            Err(message) => cloud_error(500, message),
        };
    }
    let requested: Vec<String> = payload
        .get("scopes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let scopes: Vec<String> = STANDARD_CLIENT_SCOPES
        .iter()
        .filter(|scope| requested.iter().any(|s| s == *scope))
        .map(|s| s.to_string())
        .collect();
    if scopes.is_empty() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "message": "The client holds no access a pairing could carry." }),
        );
    }
    let client_label = payload
        .get("clientLabel")
        .and_then(Value::as_str)
        .unwrap_or("T3 Code client");
    let label: String = client_label.chars().take(80).collect();
    match issue_pairing_credential(
        &state,
        &scopes,
        Some(&format!("{label} · via {via}")),
        None,
        None,
        None,
        3 * 60 * 1000,
        false,
    ) {
        Ok(issued) => credential_headers(json_response(
            StatusCode::OK,
            json!({
                "credential": issued["credential"],
                "expiresAt": issued["expiresAt"],
            }),
        )),
        Err(message) => cloud_error(500, message),
    }
}

pub async fn callback(Query(query): Query<HashMap<String, String>>) -> Response {
    let code = query.get("code").map(String::as_str).unwrap_or("");
    let state = query.get("state").map(String::as_str).unwrap_or("");
    if code.is_empty() || state.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid T3 Connect authorization callback.",
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\" /><title>T3 Connect authorization complete</title></head><body><main><h1>Authorization complete</h1><p>You can close this window and return to T3 Code.</p></main></body></html>",
    )
        .into_response()
}

// silence unused import warnings from older Session helper
#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Auth;
    use crate::bootstrap::Bootstrap;
    use crate::db::Database;
    use crate::settings::SettingsStore;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_state() -> (Arc<AppState>, tempfile_dir::TempDir) {
        let dir = tempfile_dir::TempDir::new();
        let bootstrap = Bootstrap {
            mode: "web".into(),
            port: 3773,
            host: "127.0.0.1".into(),
            t3_home: dir.path().to_string_lossy().into_owned(),
            desktop_bootstrap_token: Some("boot-token".into()),
            desktop_readiness_secret: None,
        };
        let db = Database::open(dir.path()).unwrap();
        let auth = Auth::load(dir.path(), Some("boot-token".into())).unwrap();
        let settings = SettingsStore::load(dir.path()).unwrap();
        let state = Arc::new(AppState::new(
            bootstrap,
            dir.path().to_path_buf(),
            db,
            auth,
            settings,
            None,
        ));
        (state, dir)
    }

    async fn json_of(res: Response) -> (StatusCode, Value) {
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn post(
        state: Arc<AppState>,
        path: &str,
        body: &str,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .header("host", "127.0.0.1:3773");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = crate::http::router(state)
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        json_of(res).await
    }

    async fn get(state: Arc<AppState>, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("GET")
            .uri(path)
            .header("host", "127.0.0.1:3773");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = crate::http::router(state)
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        json_of(res).await
    }

    async fn desktop_token(state: Arc<AppState>) -> String {
        let body = "grant_type=urn:ietf:params:oauth:grant-type:token-exchange&subject_token=boot-token&subject_token_type=urn:t3:params:oauth:token-type:environment-bootstrap&requested_token_type=urn:ietf:params:oauth:token-type:access_token";
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("host", "127.0.0.1:3773")
            .body(Body::from(body))
            .unwrap();
        let res = crate::http::router(state).oneshot(req).await.unwrap();
        let (_, json) = json_of(res).await;
        json["access_token"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn pairing_token_exchange_and_revoke() {
        let (state, _dir) = test_state();
        let admin = desktop_token(state.clone()).await;
        let (status, pairing) = post(
            state.clone(),
            "/api/auth/pairing-token",
            r#"{"scopes":["orchestration:read","access:write"]}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let credential = pairing["credential"].as_str().unwrap();
        let body = format!(
            "grant_type=urn:ietf:params:oauth:grant-type:token-exchange&subject_token={credential}&subject_token_type=urn:t3:params:oauth:token-type:environment-bootstrap&requested_token_type=urn:ietf:params:oauth:token-type:access_token"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let res = crate::http::router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        let (status, token_json) = json_of(res).await;
        assert_eq!(status, StatusCode::OK);
        assert!(token_json["access_token"].as_str().unwrap().len() > 10);
        assert!(token_json["scope"]
            .as_str()
            .unwrap()
            .contains("orchestration:read"));

        let (status, ticket) = post(
            state.clone(),
            "/api/auth/websocket-ticket/rpc",
            "",
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(ticket["ticket"].as_str().unwrap().len() > 8);

        let id = pairing["id"].as_str().unwrap();
        let (status, _) = post(
            state.clone(),
            "/api/auth/pairing-token",
            r#"{}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, revoked) = post(
            state.clone(),
            "/api/auth/pairing-links/revoke",
            &format!(r#"{{"id":"{id}"}}"#),
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // already consumed
        assert_eq!(revoked["revoked"], json!(false));
    }

    #[tokio::test]
    async fn mcp_oauth_register_authorize_and_metadata() {
        let (state, _dir) = test_state();
        let (status, meta) = get(
            state.clone(),
            "/.well-known/oauth-authorization-server",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            meta["token_endpoint"],
            json!("http://127.0.0.1:3773/oauth/mcp/token")
        );
        let (status, resource) = get(
            state.clone(),
            "/.well-known/oauth-protected-resource/mcp",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resource["resource"], json!("http://127.0.0.1:3773/mcp"));

        let (status, client) = post(
            state.clone(),
            "/oauth/mcp/register",
            r#"{"client_name":"Bot","redirect_uris":["http://127.0.0.1:51234/callback"]}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let client_id = client["client_id"].as_str().unwrap();
        let challenge = "a".repeat(43);
        let path = format!(
            "/oauth/mcp/authorize?response_type=code&client_id={}&redirect_uri=http://127.0.0.1:51234/callback&code_challenge={challenge}&code_challenge_method=S256",
            urlencoding_lite(client_id)
        );
        let req = Request::builder()
            .method("GET")
            .uri(&path)
            .header("host", "127.0.0.1:3773")
            .body(Body::empty())
            .unwrap();
        let res = crate::http::router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/connect-agent?"));

        let admin = desktop_token(state.clone()).await;
        let (status, pairing) = post(
            state.clone(),
            "/api/auth/pairing-token",
            r#"{"access":"auto"}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let code = pairing["credential"].as_str().unwrap();
        let decision = json!({
            "authorization": {
                "response_type": "code",
                "client_id": client_id,
                "redirect_uri": "http://127.0.0.1:51234/callback",
                "code_challenge": challenge,
                "code_challenge_method": "S256"
            },
            "decision": { "_tag": "pairing-code", "access": "auto", "code": code }
        });
        let (status, decided) = post(
            state.clone(),
            "/oauth/mcp/decision",
            &decision.to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        let redirect = decided["redirectTo"].as_str().unwrap();
        let auth_code = url::Url::parse(redirect)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let verifier = "b".repeat(43);
        let token_body = format!(
            "grant_type=authorization_code&code={auth_code}&redirect_uri=http://127.0.0.1:51234/callback&client_id={}&code_verifier={verifier}",
            urlencoding_lite(client_id)
        );
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/mcp/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("host", "127.0.0.1:3773")
            .body(Body::from(token_body))
            .unwrap();
        let res = crate::http::router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let verifier = "c".repeat(43);
        let challenge = {
            use base64::Engine;
            use sha2::{Digest, Sha256};
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(Sha256::digest(verifier.as_bytes()))
        };
        let path_challenge = challenge.clone();
        let decision = json!({
            "authorization": {
                "response_type": "code",
                "client_id": client_id,
                "redirect_uri": "http://127.0.0.1:51234/callback",
                "code_challenge": path_challenge,
                "code_challenge_method": "S256"
            },
            "decision": { "_tag": "browser-session", "access": "read-only", "csrfToken": "nope" }
        });
        let (status, _) = post(
            state.clone(),
            "/oauth/mcp/decision",
            &decision.to_string(),
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let approval_body = json!({
            "response_type": "code",
            "client_id": client_id,
            "redirect_uri": "http://127.0.0.1:51234/callback",
            "code_challenge": challenge,
            "code_challenge_method": "S256"
        });
        let (status, approval) = post(
            state.clone(),
            "/oauth/mcp/approval",
            &approval_body.to_string(),
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{approval}");
        let csrf = approval["csrfToken"].as_str().unwrap();
        let decision = json!({
            "authorization": approval_body,
            "decision": { "_tag": "browser-session", "access": "read-only", "csrfToken": csrf }
        });
        let (status, decided) = post(
            state.clone(),
            "/oauth/mcp/decision",
            &decision.to_string(),
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        let redirect = decided["redirectTo"].as_str().unwrap();
        let auth_code = url::Url::parse(redirect)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let token_body = format!(
            "grant_type=authorization_code&code={auth_code}&redirect_uri=http://127.0.0.1:51234/callback&client_id={}&code_verifier={verifier}",
            urlencoding_lite(client_id)
        );
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/mcp/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("host", "127.0.0.1:3773")
            .body(Body::from(token_body))
            .unwrap();
        let res = crate::http::router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        let (status, token_json) = json_of(res).await;
        assert_eq!(status, StatusCode::OK, "{token_json}");
        let mcp_token = token_json["access_token"].as_str().unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/mcp/revoke")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("token={mcp_token}")))
            .unwrap();
        let res = crate::http::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn connect_and_callback_routes() {
        let (state, _dir) = test_state();
        let admin = desktop_token(state.clone()).await;
        let (status, link) = get(state.clone(), "/api/connect/link-state", Some(&admin)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(link["linked"], json!(false));
        assert_eq!(link["linkableHere"], json!(true));

        let (status, reach) = post(
            state.clone(),
            "/api/connect/reachability",
            "{}",
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reach["cause"], json!("not_linked"));

        let (status, live) = post(
            state.clone(),
            "/api/connect/live-activity-preference",
            r#"{"liveActivitiesEnabled":true}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(live["ok"], json!(false));

        let (status, proof) = post(
            state.clone(),
            "/api/connect/link-proof",
            r#"{"challenge":"abc","relayIssuer":"https://relay.example","endpoint":{"httpBaseUrl":"https://x","wsBaseUrl":"wss://x","providerKind":"manual"},"origin":{"localHttpHost":"127.0.0.1","localHttpPort":3773}}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{proof}");
        assert!(proof.as_str().unwrap().split('.').count() == 3);

        let (status, _) = get(state.clone(), "/callback", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, others) = post(
            state.clone(),
            "/api/auth/clients/revoke-others",
            "{}",
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(others["revokedCount"].as_u64().is_some());

        let (status, approve) = post(
            state.clone(),
            "/api/auth/connect-devices/approve",
            r#"{"pairingLinkId":"missing"}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(approve["approved"], json!(false));

        let (status, revoke_device) = post(
            state.clone(),
            "/api/auth/connect-devices/revoke",
            r#"{"proofKeyThumbprint":"abc"}"#,
            Some(&admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(revoke_device["revoked"], json!(false));
    }

    fn urlencoding_lite(value: &str) -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    }

    mod tempfile_dir {
        use std::path::{Path, PathBuf};
        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn new() -> Self {
                let path =
                    std::env::temp_dir().join(format!("rs3-http-auth-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
