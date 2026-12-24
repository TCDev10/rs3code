//! Guest shares: create RPC and /api/guest HTTP routes.

use crate::auth::now_ms;
use crate::integrations::{
    cookie_value, empty_status, ensure_secret, fail_tagged, hmac_eq, hmac_sign, json_status,
    now_iso, parse_iso_ms, query_param, random_b64, read_body, save_thread_payload, setting_bool,
    sse_response, thread_history_page, turn_item, RpcError,
};
use crate::state::AppState;
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

const TTL_MS: i64 = 24 * 60 * 60 * 1000;
const SIGNING: &str = "guest-share-signing-key";
const NAME_MAX: usize = 40;
const TEXT_MAX: usize = 4_000;

fn create_error(reason: &str) -> RpcError {
    fail_tagged("GuestShareCreateError", json!({ "reason": reason }))
}

fn access_message(reason: &str) -> &'static str {
    match reason {
        "invalid" => "This guest link is not valid.",
        "inactive" => "This guest link is no longer active.",
        "used" => "This guest link was already used.",
        "busy" => "Wait for the owner to answer your earlier messages.",
        "stale_page" => "This page is for an older guest link. Reload it to continue.",
        "unavailable" => "This item is not available.",
        "empty" => "Write a message or attach a file.",
        "too_many_files" => "Attach up to 4 files to a message.",
        "too_large" => "Attached files can total up to 10 MB per message.",
        "unsupported_file" => {
            "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP."
        }
        "files_busy" => {
            "Wait for the owner to answer your earlier messages before you attach more files."
        }
        _ => "The owner's server rejected this request.",
    }
}

fn access_status(reason: &str) -> StatusCode {
    match reason {
        "invalid" | "inactive" | "unavailable" => StatusCode::FORBIDDEN,
        "empty" | "too_many_files" | "too_large" | "unsupported_file" => StatusCode::BAD_REQUEST,
        _ => StatusCode::CONFLICT,
    }
}

fn access_response(reason: &str) -> Response {
    json_status(
        access_status(reason),
        json!({ "reason": reason, "message": access_message(reason) }),
    )
}

fn connect_host(state: &AppState) -> Option<String> {
    if let Some(host) = state.integrations.guest_host.lock().unwrap().clone() {
        if !host.is_empty() {
            return Some(host);
        }
    }
    for name in ["connect-hostname", "relay-hostname"] {
        if let Some(bytes) = crate::integrations::read_secret(state, name) {
            if let Ok(text) = String::from_utf8(bytes) {
                let host = text.trim().to_string();
                if !host.is_empty() {
                    return Some(host);
                }
            }
        }
    }
    None
}

fn invite_signature(state: &AppState, share_id: &str) -> String {
    let key = ensure_secret(state, SIGNING);
    let full = hmac_sign(&key, &format!("guest-invite:{share_id}"));
    let raw = URL_SAFE_NO_PAD.decode(&full).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(&raw[..raw.len().min(16)])
}

fn sign_invite(state: &AppState, share_id: &str) -> String {
    format!("{share_id}.{}", invite_signature(state, share_id))
}

fn sign_session(state: &AppState, thread_id: &str, share_id: &str) -> String {
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "kind": "session",
            "threadId": thread_id,
            "shareId": share_id,
        }))
        .unwrap_or_default(),
    );
    let key = ensure_secret(state, SIGNING);
    format!("{payload}.{}", hmac_sign(&key, &payload))
}

fn find_share_thread(state: &AppState, share_id: &str) -> Option<(String, Value)> {
    for archived in [false, true] {
        for shell in state.db.threads(archived) {
            let Some(id) = shell.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(thread) = state.db.thread_payload(id) {
                if thread.pointer("/guestShare/id").and_then(Value::as_str) == Some(share_id) {
                    return Some((id.to_string(), thread));
                }
            }
        }
    }
    None
}

fn share_live(
    state: &AppState,
    thread: &Value,
    share_id: &str,
    session: bool,
) -> Result<Value, &'static str> {
    if !setting_bool(state, "guestSharingEnabled") {
        return Err("inactive");
    }
    let share = thread.get("guestShare").cloned().ok_or("inactive")?;
    if share.get("id").and_then(Value::as_str) != Some(share_id) {
        return Err("inactive");
    }
    if thread
        .get("archivedAt")
        .map(|v| !v.is_null())
        .unwrap_or(false)
        || thread
            .get("deletedAt")
            .map(|v| !v.is_null())
            .unwrap_or(false)
    {
        return Err("inactive");
    }
    let expires = share.get("expiresAt").and_then(Value::as_str).unwrap_or("");
    if parse_iso_ms(expires).unwrap_or(0) <= now_ms() {
        return Err("inactive");
    }
    if session && share.get("guestName").map(|v| v.is_null()).unwrap_or(true) {
        return Err("inactive");
    }
    if let Some(host) = connect_host(state) {
        if share.get("host").and_then(Value::as_str) != Some(host.as_str()) {
            return Err("inactive");
        }
    }
    Ok(share)
}

fn verify_invite(state: &AppState, token: &str) -> Result<(String, String, Value), &'static str> {
    let (share_id, sig) = token.split_once('.').ok_or("invalid")?;
    if token.matches('.').count() != 1 {
        return Err("invalid");
    }
    if !hmac_eq(sig, &invite_signature(state, share_id)) {
        return Err("invalid");
    }
    let (thread_id, thread) = find_share_thread(state, share_id).ok_or("inactive")?;
    share_live(state, &thread, share_id, false)?;
    Ok((thread_id, share_id.to_string(), thread))
}

fn verify_session(
    state: &AppState,
    token: &str,
) -> Result<(String, String, Value, Value), &'static str> {
    let (payload, sig) = token.split_once('.').ok_or("invalid")?;
    if token.matches('.').count() != 1 {
        return Err("invalid");
    }
    let key = ensure_secret(state, SIGNING);
    if !hmac_eq(sig, &hmac_sign(&key, payload)) {
        return Err("invalid");
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| "invalid")?;
    let claims: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid")?;
    if claims.get("kind").and_then(Value::as_str) != Some("session") {
        return Err("invalid");
    }
    let thread_id = claims
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or("invalid")?
        .to_string();
    let share_id = claims
        .get("shareId")
        .and_then(Value::as_str)
        .ok_or("invalid")?
        .to_string();
    let thread = state.db.thread_payload(&thread_id).ok_or("inactive")?;
    let share = share_live(state, &thread, &share_id, true)?;
    Ok((thread_id, share_id, thread, share))
}

pub fn create(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    if !setting_bool(state, "guestSharingEnabled") {
        return Err(create_error("disabled"));
    }
    let Some(host) = connect_host(state) else {
        return Err(create_error("connect_unavailable"));
    };
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let mut thread = state
        .db
        .thread_payload(thread_id)
        .ok_or_else(|| create_error("thread_unavailable"))?;
    if thread
        .get("archivedAt")
        .map(|v| !v.is_null())
        .unwrap_or(false)
    {
        return Err(create_error("thread_unavailable"));
    }
    if thread
        .pointer("/guestShare/messages")
        .and_then(Value::as_array)
        .map(|m| {
            m.iter()
                .any(|msg| msg.get("status").and_then(Value::as_str) == Some("pending"))
        })
        .unwrap_or(false)
    {
        return Err(create_error("thread_unavailable"));
    }
    let share_id = random_b64(16);
    let now = now_iso();
    let expires = crate::auth::iso(now_ms() + TTL_MS);
    let share = json!({
        "id": share_id,
        "host": host,
        "createdAt": now,
        "expiresAt": expires,
        "guestName": null,
        "messages": [],
    });
    thread["guestShare"] = share.clone();
    thread["updatedAt"] = json!(now);
    save_thread_payload(state, thread_id, &thread).map_err(|_| create_error("read_failed"))?;
    let latest = state
        .db
        .thread_payload(thread_id)
        .ok_or_else(|| create_error("read_failed"))?;
    if latest.pointer("/guestShare/id").and_then(Value::as_str) != Some(share_id.as_str()) {
        return Err(create_error("changed"));
    }
    let credential = sign_invite(state, &share_id);
    Ok(json!({
        "url": format!("https://{host}/guest#{credential}"),
        "share": latest.get("guestShare").cloned().unwrap_or(share),
    }))
}

fn session_token(headers: &HeaderMap, share_id: Option<&str>) -> String {
    share_id
        .and_then(|id| cookie_value(headers, &format!("t3_guest_{id}")))
        .unwrap_or_default()
}

fn name_ok(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= NAME_MAX
        && !trimmed.chars().any(|c| c.is_control() || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
}

fn guest_view(state: &AppState, thread: &Value, share: &Value) -> Option<Value> {
    let guest_name = share.get("guestName").and_then(Value::as_str)?;
    let model = thread
        .pointer("/modelSelection/model")
        .and_then(Value::as_str)
        .unwrap_or("model");
    let instance = thread
        .pointer("/modelSelection/instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let providers = state
        .server_config()
        .get("providers")
        .cloned()
        .unwrap_or(json!([]));
    let provider = providers.as_array().and_then(|list| {
        list.iter()
            .find(|p| p.get("instanceId").and_then(Value::as_str) == Some(instance))
    });
    Some(json!({
        "shareId": share.get("id"),
        "title": thread.get("title").cloned().unwrap_or(json!("")),
        "guestName": guest_name,
        "expiresAt": share.get("expiresAt"),
        "messages": share.get("messages").cloned().unwrap_or(json!([])),
        "model": {
            "driver": provider.and_then(|p| p.get("driver")).cloned().unwrap_or(Value::Null),
            "name": model,
        }
    }))
}

fn without_file_text(item: &Value) -> Value {
    if item.get("type").and_then(Value::as_str) != Some("file_change") {
        return item.clone();
    }
    let mut shown = item.clone();
    if let Some(obj) = shown.as_object_mut() {
        obj.remove("diffStr");
        obj.remove("oldStr");
        obj.remove("newStr");
    }
    shown
}

#[derive(Debug, PartialEq, Eq)]
enum GuestStreamEnd {
    Open,
    /// Closing the share, archiving, deleting or expiry ends the stream with `ended`.
    Ended,
    /// Unlinking T3 Connect or turning guest sharing off closes the stream quietly.
    Quiet,
}

/// Decides whether a live guest stream stays open, like the TypeScript guest stream.
fn guest_stream_end(
    state: &AppState,
    thread_id: &str,
    share_id: &str,
    share_host: &str,
) -> GuestStreamEnd {
    if !setting_bool(state, "guestSharingEnabled") {
        return GuestStreamEnd::Quiet;
    }
    if connect_host(state).as_deref() != Some(share_host) {
        return GuestStreamEnd::Quiet;
    }
    let Some(thread) = state.db.thread_payload(thread_id) else {
        return GuestStreamEnd::Ended;
    };
    let set = |key: &str| thread.get(key).map(|v| !v.is_null()).unwrap_or(false);
    if set("archivedAt") || set("deletedAt") {
        return GuestStreamEnd::Ended;
    }
    let share = thread.get("guestShare").cloned().unwrap_or(Value::Null);
    if share.get("id").and_then(Value::as_str) != Some(share_id) {
        return GuestStreamEnd::Ended;
    }
    let expires = share.get("expiresAt").and_then(Value::as_str).unwrap_or("");
    if parse_iso_ms(expires).unwrap_or(0) <= now_ms() {
        return GuestStreamEnd::Ended;
    }
    GuestStreamEnd::Open
}

pub async fn http(state: Arc<AppState>, req: Request) -> Response {
    let (method, uri, headers, body) = read_body(req).await;
    let path = crate::integrations::percent_decode(uri.path());
    if path == "/api/guest/redeem" && method == axum::http::Method::POST {
        if body.len() > 64 * 1024 {
            return access_response("too_large");
        }
        let payload: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return json_status(
                    StatusCode::BAD_REQUEST,
                    json!({ "reason": "invalid", "message": "The request was not valid." }),
                )
            }
        };
        let credential = payload
            .get("credential")
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
        if credential.is_empty() || !name_ok(name) {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        }
        let (thread_id, share_id, mut thread) = match verify_invite(&state, credential) {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        if thread
            .pointer("/guestShare/guestName")
            .map(|v| !v.is_null())
            .unwrap_or(false)
        {
            return access_response("used");
        }
        thread["guestShare"]["guestName"] = json!(name.trim());
        thread["updatedAt"] = json!(now_iso());
        if save_thread_payload(&state, &thread_id, &thread).is_err() {
            return access_response("rejected");
        }
        let token = sign_session(&state, &thread_id, &share_id);
        let mut res = empty_status(StatusCode::NO_CONTENT);
        let cookie = format!(
            "t3_guest_{share_id}={token}; Path=/api/guest; HttpOnly; Secure; SameSite=Strict; Max-Age={}",
            TTL_MS / 1000
        );
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            res.headers_mut().insert(header::SET_COOKIE, v);
        }
        return res;
    }

    let share_q = query_param(&uri, "share");
    let token = session_token(&headers, share_q.as_deref());

    if path == "/api/guest/session" && method == axum::http::Method::GET {
        return match verify_session(&state, &token) {
            Ok(_) => empty_status(StatusCode::NO_CONTENT),
            Err(reason) => access_response(reason),
        };
    }

    if path == "/api/guest/messages" && method == axum::http::Method::POST {
        let (thread_id, share_id, mut thread, share) = match verify_session(&state, &token) {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if payload.get("shareId").and_then(Value::as_str) != Some(share_id.as_str()) {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        }
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            return access_response("empty");
        }
        if text.chars().count() > TEXT_MAX {
            return access_response("too_large");
        }
        let pending = share
            .get("messages")
            .and_then(Value::as_array)
            .map(|m| {
                m.iter()
                    .filter(|msg| msg.get("status").and_then(Value::as_str) == Some("pending"))
                    .count()
            })
            .unwrap_or(0);
        if pending >= 3 {
            return access_response("busy");
        }
        let mut messages = share
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        messages.push(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "text": text,
            "status": "pending",
            "submittedAt": now_iso(),
        }));
        thread["guestShare"]["messages"] = json!(messages);
        thread["updatedAt"] = json!(now_iso());
        if save_thread_payload(&state, &thread_id, &thread).is_err() {
            return access_response("rejected");
        }
        return empty_status(StatusCode::NO_CONTENT);
    }

    let verified = verify_session(&state, &token);

    if path == "/api/guest/stream" && method == axum::http::Method::GET {
        let (thread_id, share_id, thread, share) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        if let Some(view) = guest_view(&state, &thread, &share) {
            let _ = tx.send(format!(
                "data: {}\n\n",
                json!({ "type": "view", "view": view })
            ));
        }
        if let Some(mut projection) = state.db.thread_projection(&thread_id) {
            if let Some(items) = projection
                .get_mut("turnItems")
                .and_then(Value::as_array_mut)
            {
                for item in items.iter_mut() {
                    *item = without_file_text(item);
                }
            }
            let snapshot = json!({
                "kind": "snapshot",
                "snapshotSequence": state.db.max_sequence(),
                "projection": projection,
            });
            let _ = tx.send(format!(
                "data: {}\n\n",
                json!({ "type": "thread", "item": snapshot })
            ));
        }
        let share_host = share
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let expires_at = share
            .get("expiresAt")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let until_expiry =
            std::time::Duration::from_millis(expires_at.saturating_sub(now_ms()).max(0) as u64);
        let expiry = tokio::time::sleep(until_expiry);
        let mut expired = false;
        let mut changes = state.thread_changes.subscribe();
        let stream_state = state.clone();
        tokio::spawn(async move {
            tokio::pin!(expiry);
            let ended = format!("data: {}\n\n", json!({ "type": "ended" }));
            // Access that ends without a thread event (expiry, unlink, the beta switch) is
            // rechecked on the TypeScript interval.
            let mut recheck = tokio::time::interval(std::time::Duration::from_secs(30));
            recheck.tick().await;
            let mut ping = tokio::time::interval(std::time::Duration::from_secs(20));
            ping.tick().await;
            loop {
                let forward;
                tokio::select! {
                    item = changes.recv() => {
                        match item {
                            Ok((tid, value)) if tid == thread_id => forward = Some(value),
                            Ok(_) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                    _ = ping.tick() => {
                        if tx.send(": ping\n\n".into()).is_err() { break; }
                        continue;
                    }
                    _ = recheck.tick() => forward = None,
                    _ = &mut expiry, if !expired => {
                        expired = true;
                        forward = None;
                    }
                }
                match guest_stream_end(&stream_state, &thread_id, &share_id, &share_host) {
                    GuestStreamEnd::Ended => {
                        let _ = tx.send(ended);
                        break;
                    }
                    GuestStreamEnd::Quiet => break,
                    GuestStreamEnd::Open => {}
                }
                if let Some(value) = forward {
                    let event = json!({ "type": "thread", "item": value });
                    if tx.send(format!("data: {event}\n\n")).is_err() {
                        break;
                    }
                }
            }
        });
        return sse_response(rx);
    }

    if path == "/api/guest/item" && method == axum::http::Method::GET {
        let (thread_id, _, _, _) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let Some(item_id) = query_param(&uri, "item") else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        };
        match turn_item(&state, &thread_id, &item_id) {
            Some(mut body) => {
                if let Some(item) = body.get("item").cloned() {
                    if !item.is_null() {
                        body["item"] = without_file_text(&item);
                    }
                }
                json_status(StatusCode::OK, body)
            }
            None => access_response("unavailable"),
        }
    } else if path == "/api/guest/history" && method == axum::http::Method::GET {
        let (thread_id, _, _, _) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let Some(cursor) = query_param(&uri, "cursor") else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        };
        match thread_history_page(&state, &thread_id, &cursor) {
            Some(page) => json_status(StatusCode::OK, page),
            None => access_response("unavailable"),
        }
    } else if path == "/api/guest/command-output" && method == axum::http::Method::GET {
        if verified.is_err() {
            return access_response(verified.err().unwrap());
        }
        if query_param(&uri, "item").is_none() {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        }
        let (thread_id, _, _, _) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let Some(body) = turn_item(
            &state,
            &thread_id,
            &query_param(&uri, "item").unwrap_or_default(),
        ) else {
            return access_response("unavailable");
        };
        if body.pointer("/item/type").and_then(Value::as_str) != Some("command_execution") {
            return access_response("unavailable");
        }
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let running = !matches!(
            body.pointer("/item/status").and_then(Value::as_str),
            Some("completed" | "failed" | "cancelled" | "interrupted")
        );
        let text = body
            .pointer("/item/output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let _ = tx.send(format!(
            "data: {}\n\n",
            json!({
                "kind": "replace",
                "text": text,
                "truncated": false,
                "running": running,
            })
        ));
        if running {
            let _ = tx.send(format!(
                "data: {}\n\n",
                json!({
                    "kind": "replace",
                    "text": text,
                    "truncated": false,
                    "running": false,
                })
            ));
        }
        sse_response(rx)
    } else if path == "/api/guest/render" && method == axum::http::Method::GET {
        let (thread_id, _, _, _) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let Some(item_id) = query_param(&uri, "item") else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        };
        let Some(body) = turn_item(&state, &thread_id, &item_id) else {
            return access_response("unavailable");
        };
        let html = body
            .pointer("/item/html")
            .or_else(|| body.pointer("/item/output"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if html.is_empty() {
            return access_response("unavailable");
        }
        let mut res = (StatusCode::OK, html.to_string()).into_response();
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        res.headers_mut().insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'none'; sandbox"),
        );
        res
    } else if path == "/api/guest/attachment" && method == axum::http::Method::GET {
        if verified.is_err() {
            return access_response(verified.err().unwrap());
        }
        let Some(attachment_id) = query_param(&uri, "id") else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        };
        if attachment_id.contains(['/', '\\', '.']) {
            return access_response("unavailable");
        }
        let (thread_id, _, thread, share) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let found = share
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .chain(
                state
                    .db
                    .thread_projection(&thread_id)
                    .and_then(|p| p.get("messages").and_then(Value::as_array).cloned())
                    .unwrap_or_default()
                    .iter(),
            )
            .find_map(|message| {
                message
                    .get("attachments")
                    .and_then(Value::as_array)
                    .and_then(|atts| {
                        atts.iter()
                            .find(|att| {
                                att.get("id").and_then(Value::as_str)
                                    == Some(attachment_id.as_str())
                            })
                            .cloned()
                    })
            });
        let _ = thread;
        let Some(attachment) = found else {
            return access_response("unavailable");
        };
        let dir = state.t3_home.join("userdata").join("attachments");
        let mut path = None;
        for ext in ["", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bin"] {
            let candidate = dir.join(format!("{attachment_id}{ext}"));
            if candidate.is_file() {
                path = Some(candidate);
                break;
            }
        }
        let Some(path) = path else {
            return access_response("unavailable");
        };
        match std::fs::read(&path) {
            Ok(bytes) => {
                let mime = attachment
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                let mut res = (StatusCode::OK, bytes).into_response();
                if let Ok(v) = HeaderValue::from_str(mime) {
                    res.headers_mut().insert(header::CONTENT_TYPE, v);
                }
                res.headers_mut().insert(
                    "x-content-type-options",
                    HeaderValue::from_static("nosniff"),
                );
                res
            }
            Err(_) => access_response("unavailable"),
        }
    } else if path == "/api/guest/media" && method == axum::http::Method::GET {
        let (_thread_id, _, thread, _) = match verified {
            Ok(v) => v,
            Err(reason) => return access_response(reason),
        };
        let Some(media) = query_param(&uri, "path") else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "reason": "invalid", "message": "The request was not valid." }),
            );
        };
        let media_path = std::path::PathBuf::from(&media);
        if !media_path.is_absolute()
            || media_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return access_response("unavailable");
        }
        let text = thread.to_string();
        if !text.contains(&media) {
            return access_response("unavailable");
        }
        match std::fs::read(&media_path) {
            Ok(bytes) => {
                let mime = match media_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                {
                    "png" => "image/png",
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    _ => return access_response("unavailable"),
                };
                let mut res = (StatusCode::OK, bytes).into_response();
                res.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                res.headers_mut().insert(
                    "x-content-type-options",
                    HeaderValue::from_static("nosniff"),
                );
                res
            }
            Err(_) => access_response("unavailable"),
        }
    } else {
        json_status(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::{insert_thread, test_state};

    #[test]
    fn create_is_disabled_by_default() {
        let (_home, state) = test_state();
        let err = create(&state, &json!({ "threadId": "t" })).unwrap_err();
        match err {
            RpcError::Fail(v) => {
                assert_eq!(v["_tag"], "GuestShareCreateError");
                assert_eq!(v["reason"], "disabled");
            }
            _ => panic!("fail"),
        }
    }

    #[test]
    fn create_needs_connect_when_enabled() {
        let (_home, state) = test_state();
        state
            .settings
            .apply_patch(&json!({ "guestSharingEnabled": true }));
        insert_thread(
            &state,
            &json!({
                "id": "thread-g",
                "projectId": "p",
                "title": "Shared",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        let err = create(&state, &json!({ "threadId": "thread-g" })).unwrap_err();
        match err {
            RpcError::Fail(v) => assert_eq!(v["reason"], "connect_unavailable"),
            _ => panic!("fail"),
        }
        *state.integrations.guest_host.lock().unwrap() = Some("guest.example.test".into());
        let created = create(&state, &json!({ "threadId": "thread-g" })).unwrap();
        assert!(created["url"]
            .as_str()
            .unwrap()
            .starts_with("https://guest.example.test/guest#"));
        assert_eq!(created["share"]["host"], "guest.example.test");
        let token = created["url"].as_str().unwrap().split('#').nth(1).unwrap();
        assert!(verify_invite(&state, token).is_ok());
    }
    #[test]
    fn guest_stream_ends_when_the_share_closes_and_closes_quietly_when_unlinked() {
        let (_home, state) = test_state();
        state
            .settings
            .apply_patch(&json!({ "guestSharingEnabled": true }));
        *state.integrations.guest_host.lock().unwrap() = Some("guest.example.test".into());
        insert_thread(
            &state,
            &json!({
                "id": "thread-s",
                "projectId": "p",
                "title": "Shared",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        let created = create(&state, &json!({ "threadId": "thread-s" })).unwrap();
        let share_id = created["share"]["id"].as_str().unwrap().to_string();
        let check = || guest_stream_end(&state, "thread-s", &share_id, "guest.example.test");
        assert_eq!(check(), GuestStreamEnd::Open);

        let mut thread = state.db.thread_payload("thread-s").unwrap();
        thread["guestShare"]["expiresAt"] = json!("2000-01-01T00:00:00.000Z");
        save_thread_payload(&state, "thread-s", &thread).unwrap();
        assert_eq!(check(), GuestStreamEnd::Ended);

        thread["guestShare"] = Value::Null;
        save_thread_payload(&state, "thread-s", &thread).unwrap();
        assert_eq!(check(), GuestStreamEnd::Ended);

        *state.integrations.guest_host.lock().unwrap() = None;
        assert_eq!(check(), GuestStreamEnd::Quiet);
    }
}
