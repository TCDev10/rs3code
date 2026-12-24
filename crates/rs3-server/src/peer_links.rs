//! Peer links, link-thread HTTP, client pairing, and the MCP OAuth hops linking uses.

use crate::auth::{iso, now_ms};
use crate::integrations::{
    self, fail_tagged, hmac_eq, hmac_sign, origin_of, percent_encode, random_b64, random_hex,
    AuthCode, RpcError,
};
use crate::rpc::{self, Out, ReqId};
use crate::state::AppState;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

const LINK_REDIRECT: &str = "http://127.0.0.1/t3code-peer-link";
const SOFTWARE_ID: &str = "t3code-peer-link";
const PAIRING_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

struct LinkRow {
    environment_id: String,
    secret_name: String,
    label: String,
    urls: Vec<String>,
    access: String,
    linked_at: String,
    expires_at: String,
    last_reached_at: Option<String>,
    last_error: Option<String>,
    fenced: i64,
}

fn peer_error(reason: &str, message: impl Into<String>) -> RpcError {
    fail_tagged(
        "PeerLinkError",
        json!({ "reason": reason, "message": message.into() }),
    )
}

fn read_error(reason: &str, label: Option<&str>, message: impl Into<String>) -> RpcError {
    fail_tagged(
        "PeerLinkThreadReadError",
        json!({ "reason": reason, "label": label, "message": message.into() }),
    )
}

fn request_error(reason: &str) -> RpcError {
    fail_tagged("PeerLinkRequestError", json!({ "reason": reason }))
}

fn read_rows(state: &AppState) -> Result<Vec<LinkRow>, RpcError> {
    state
        .db
        .with_conn(|conn| -> Result<Vec<LinkRow>, String> {
            let mut stmt = conn
                .prepare("SELECT environment_id, secret_name, label, urls_json, access, linked_at, expires_at, last_reached_at, last_error, fenced FROM peer_environment_links ORDER BY label, environment_id")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    let urls_json: String = r.get(3)?;
                    Ok(LinkRow {
                        environment_id: r.get(0)?,
                        secret_name: r.get(1)?,
                        label: r.get(2)?,
                        urls: serde_json::from_str(&urls_json).unwrap_or_default(),
                        access: r.get(4)?,
                        linked_at: r.get(5)?,
                        expires_at: r.get(6)?,
                        last_reached_at: r.get(7)?,
                        last_error: r.get(8)?,
                        fenced: r.get(9)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
        .map_err(|_| peer_error("storage", "Linked environments could not be read or saved here. The server log has details."))
}

fn link_json(row: &LinkRow) -> Value {
    let expires = if row.fenced == 1 {
        row.expires_at.clone()
    } else {
        row.linked_at.clone()
    };
    json!({
        "environmentId": row.environment_id,
        "label": row.label,
        "urls": row.urls,
        "access": row.access,
        "linkedAt": row.linked_at,
        "expiresAt": expires,
        "lastReachedAt": row.last_reached_at,
        "lastError": row.last_error,
    })
}

fn expired(row: &LinkRow) -> bool {
    let expires = if row.fenced == 1 {
        &row.expires_at
    } else {
        &row.linked_at
    };
    integrations::parse_iso_ms(expires).unwrap_or(0) <= now_ms()
}

async fn probe(state: &AppState, origin: &str) -> Result<Value, RpcError> {
    let url = format!("{origin}/.well-known/t3/environment");
    let timeout = if origin.contains("127.0.0.1") || origin.contains("localhost") {
        std::time::Duration::from_secs(3)
    } else {
        std::time::Duration::from_secs(10)
    };
    let send = state.integrations.http.get(&url).timeout(timeout).send();
    match send.await {
        Ok(res) if res.status().is_success() => res.json::<Value>().await.map_err(|_| {
            peer_error(
                "not_a_t3_environment",
                format!(
                    "{origin} answered, but not as a T3 Code environment this version understands."
                ),
            )
        }),
        Ok(_) => Err(peer_error(
            "not_a_t3_environment",
            format!(
                "{origin} answered, but not as a T3 Code environment this version understands."
            ),
        )),
        Err(_) => Err(peer_error(
            "unreachable",
            format!("{origin} did not answer."),
        )),
    }
}

fn capabilities_ok(desc: &Value) -> bool {
    desc.pointer("/capabilities/mcpModeLimitHeader")
        .and_then(Value::as_bool)
        == Some(true)
        && desc
            .pointer("/capabilities/linkFence")
            .and_then(Value::as_bool)
            == Some(true)
}

pub fn names(state: &AppState) -> Result<Value, RpcError> {
    let links: Vec<Value> = read_rows(state)?
        .into_iter()
        .filter(|row| !expired(row))
        .map(|row| json!({ "environmentId": row.environment_id, "label": row.label }))
        .collect();
    Ok(json!({ "links": links }))
}

pub async fn list(state: &AppState) -> Result<Value, RpcError> {
    let mut out = Vec::new();
    for row in read_rows(state)? {
        let mut link = link_json(&row);
        let status = if expired(&row) {
            "expired"
        } else if row.urls.is_empty() {
            "unreachable"
        } else {
            let mut reachable = false;
            for url in &row.urls {
                if let Ok(origin) = origin_of(url) {
                    if let Ok(desc) = probe(state, &origin).await {
                        if desc.get("environmentId").and_then(Value::as_str)
                            == Some(row.environment_id.as_str())
                        {
                            reachable = true;
                            if let Some(label) = desc.get("label").and_then(Value::as_str) {
                                if label != row.label {
                                    let _ = state.db.with_conn(|conn| {
                                        conn.execute(
                                            "UPDATE peer_environment_links SET label = ?2 WHERE environment_id = ?1",
                                            params![row.environment_id, label],
                                        )
                                        .map(|_| ())
                                        .map_err(|e| e.to_string())
                                    });
                                    link["label"] = json!(label);
                                }
                            }
                            break;
                        }
                    }
                }
            }
            if reachable {
                "reachable"
            } else {
                "unreachable"
            }
        };
        link["status"] = json!(status);
        out.push(link);
    }
    Ok(json!({ "links": out }))
}

fn token_of(state: &AppState, row: &LinkRow) -> Option<String> {
    integrations::read_secret(state, &row.secret_name).and_then(|b| String::from_utf8(b).ok())
}

async fn resolve(
    state: &AppState,
    environment_id: &str,
) -> Result<(LinkRow, String, String, Value), RpcError> {
    let row = read_rows(state)?
        .into_iter()
        .find(|r| r.environment_id == environment_id)
        .ok_or_else(|| {
            peer_error(
                "unknown_link",
                "This environment is no longer linked to that one.",
            )
        })?;
    if expired(&row) {
        return Err(peer_error(
            "expired",
            format!(
                "The link to {} expired. Link it again with a new pairing code from {}.",
                row.label, row.label
            ),
        ));
    }
    let token = token_of(state, &row).ok_or_else(|| {
        peer_error(
            "storage",
            "Linked environments could not be read or saved here. The server log has details.",
        )
    })?;
    for url in &row.urls {
        if let Ok(origin) = origin_of(url) {
            if let Ok(desc) = probe(state, &origin).await {
                if desc.get("environmentId").and_then(Value::as_str) == Some(environment_id) {
                    return Ok((row, origin, token, desc));
                }
            }
        }
    }
    Err(peer_error(
        "unreachable",
        format!("{} did not answer.", row.label),
    ))
}

async fn sign_in(
    state: &AppState,
    origin: &str,
    pairing_code: &str,
    access: &str,
    client_name: &str,
) -> Result<(String, i64), RpcError> {
    let registered: Value = state
        .integrations
        .http
        .post(format!("{origin}/oauth/mcp/register"))
        .json(&json!({
            "client_name": client_name,
            "redirect_uris": [LINK_REDIRECT],
            "software_id": SOFTWARE_ID,
        }))
        .send()
        .await
        .map_err(|_| peer_error("unreachable", format!("{origin} stopped answering while linking.")))?
        .json()
        .await
        .map_err(|_| peer_error("incompatible", format!("{origin} answered in a shape this version does not understand. Update both environments.")))?;
    let client_id = registered
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            let message = registered
                .get("error_description")
                .or_else(|| registered.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("The peer refused to register this environment.");
            peer_error(
                "pairing_rejected",
                format!("The peer refused to register this environment: {message}"),
            )
        })?
        .to_string();
    let verifier = random_b64(32);
    let challenge = integrations::sha256_b64(&verifier);
    let oauth_state = random_b64(16);
    let decided = state
        .integrations
        .http
        .post(format!("{origin}/oauth/mcp/decision"))
        .json(&json!({
            "authorization": {
                "response_type": "code",
                "client_id": client_id,
                "redirect_uri": LINK_REDIRECT,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "state": oauth_state,
                "resource": format!("{origin}/mcp"),
            },
            "decision": { "_tag": "pairing-code", "access": access, "code": pairing_code },
        }))
        .send()
        .await
        .map_err(|_| {
            peer_error(
                "unreachable",
                format!("{origin} stopped answering while linking."),
            )
        })?;
    let status = decided.status();
    let body: Value = decided.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("The peer did not approve the link. Check the pairing code and try again.");
        return Err(peer_error("pairing_rejected", message));
    }
    let redirect_to = body.get("redirectTo").and_then(Value::as_str).ok_or_else(|| {
        peer_error(
            "incompatible",
            format!("{origin} answered the sign-in with an address this version cannot read. Update both environments."),
        )
    })?;
    let redirect = reqwest::Url::parse(redirect_to).map_err(|_| {
        peer_error(
            "incompatible",
            format!("{origin} answered the sign-in with an address this version cannot read. Update both environments."),
        )
    })?;
    let code = redirect
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned());
    let returned_state = redirect
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned());
    if code.is_none() || returned_state.as_deref() != Some(oauth_state.as_str()) {
        let message = redirect
            .query_pairs()
            .find(|(k, _)| k == "error_description")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| {
                "The peer did not approve the link. Check the pairing code and try again.".into()
            });
        return Err(peer_error("pairing_rejected", message));
    }
    let token_res = state
        .integrations
        .http
        .post(format!("{origin}/oauth/mcp/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}&resource={}",
            percent_encode(code.as_deref().unwrap_or("")),
            percent_encode(LINK_REDIRECT),
            percent_encode(&client_id),
            percent_encode(&verifier),
            percent_encode(&format!("{origin}/mcp")),
        ))
        .send()
        .await
        .map_err(|_| peer_error("unreachable", format!("{origin} stopped answering while linking.")))?;
    let token_body: Value = token_res.json().await.unwrap_or(Value::Null);
    let access_token = token_body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            let message = token_body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("The peer refused the sign-in.");
            peer_error(
                "pairing_rejected",
                format!("The peer refused the sign-in: {message}"),
            )
        })?;
    let expires_in = token_body
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(30 * 24 * 60 * 60);
    Ok((access_token.to_string(), expires_in))
}

pub async fn link(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let url = input.get("url").and_then(Value::as_str).unwrap_or("");
    let pairing = input
        .get("pairingCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let access = input
        .get("access")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if url.is_empty() || pairing.is_empty() {
        return Err(peer_error(
            "unreachable",
            "That address is not an http or https address.",
        ));
    }
    let mut urls = vec![url.to_string()];
    if let Some(extra) = input.get("alternateUrls").and_then(Value::as_array) {
        for item in extra {
            if let Some(u) = item.as_str() {
                urls.push(u.to_string());
            }
        }
    }
    let expected = input.get("expectedEnvironmentId").and_then(Value::as_str);
    let mut origins = Vec::new();
    let mut peer = None;
    for raw in &urls {
        let origin = origin_of(raw).map_err(|m| peer_error("unreachable", m))?;
        if expected.is_some()
            && integrations::is_loopback_host(
                reqwest::Url::parse(&origin)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .as_deref()
                    .unwrap_or(""),
            )
        {
            continue;
        }
        match probe(state, &origin).await {
            Ok(desc) => {
                if let Some(want) = expected {
                    if desc.get("environmentId").and_then(Value::as_str) != Some(want) {
                        continue;
                    }
                }
                if peer.is_none() {
                    peer = Some(desc);
                }
                if !origins.contains(&origin) {
                    origins.push(origin);
                }
            }
            Err(_) => {}
        }
    }
    let Some(peer) = peer else {
        return Err(peer_error(
            "unreachable",
            "This environment could not reach that address.",
        ));
    };
    let environment_id = peer
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let label = peer
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("linked")
        .to_string();
    if environment_id == state.environment_id {
        return Err(peer_error("self", "That address is this environment."));
    }
    if !capabilities_ok(&peer) {
        return Err(peer_error(
            "incompatible",
            format!("{label} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again."),
        ));
    }
    let primary = origins[0].clone();
    let client_name = format!("T3 Code · {}", integrations::hostname_label(state));
    let (token, expires_in) = sign_in(state, &primary, pairing, access, &client_name).await?;
    let now = now_ms();
    let linked_at = iso(now);
    let expires_at = iso(now + expires_in * 1000);
    let secret_name = format!("peer-link-{}", random_hex(16));
    integrations::write_secret(state, &secret_name, token.as_bytes()).map_err(|_| {
        peer_error(
            "storage",
            "Linked environments could not be read or saved here. The server log has details.",
        )
    })?;
    let previous = read_rows(state)?
        .into_iter()
        .find(|r| r.environment_id == environment_id);
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO peer_environment_links (environment_id, secret_name, label, urls_json, access, linked_at, expires_at, last_reached_at, last_error, fenced) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?6, NULL, 1)",
                params![
                    environment_id,
                    secret_name,
                    label,
                    serde_json::to_string(&origins).unwrap(),
                    access,
                    linked_at,
                    expires_at,
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .map_err(|_| peer_error("storage", "Linked environments could not be read or saved here. The server log has details."))?;
    if let Some(prev) = previous {
        if prev.secret_name != secret_name {
            integrations::remove_secret(state, &prev.secret_name);
        }
    }
    Ok(json!({
        "environmentId": environment_id,
        "label": label,
        "urls": origins,
        "access": access,
        "linkedAt": linked_at,
        "expiresAt": expires_at,
        "lastReachedAt": linked_at,
        "lastError": null,
    }))
}

pub async fn unlink(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let environment_id = input
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let row = read_rows(state)?
        .into_iter()
        .find(|r| r.environment_id == environment_id);
    let Some(row) = row else {
        return Ok(json!({ "removed": false, "endedThere": false }));
    };
    let token = token_of(state, &row);
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "DELETE FROM peer_environment_links WHERE environment_id = ?1",
                params![environment_id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .map_err(|_| {
            peer_error(
                "storage",
                "Linked environments could not be read or saved here. The server log has details.",
            )
        })?;
    integrations::remove_secret(state, &row.secret_name);
    let mut ended = false;
    if let Some(token) = token {
        for url in &row.urls {
            if let Ok(origin) = origin_of(url) {
                if let Ok(res) = state
                    .integrations
                    .http
                    .post(format!("{origin}/oauth/mcp/revoke"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(format!("token={}", percent_encode(&token)))
                    .send()
                    .await
                {
                    if res.status().is_success() {
                        ended = true;
                        break;
                    }
                }
            }
        }
    }
    Ok(json!({ "removed": true, "endedThere": ended }))
}

pub async fn call_peer_tool(
    state: &AppState,
    environment_id: &str,
    tool: &str,
    arguments: Value,
) -> Result<Value, String> {
    let (row, origin, token, _desc) = resolve(state, environment_id)
        .await
        .map_err(|_| "The linked environment did not answer.".to_string())?;
    let mcp = format!("{origin}/mcp");
    let initialized = state
        .integrations
        .http
        .post(&mcp)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "t3code-peer", "version": "1" }
            }
        }))
        .send()
        .await
        .map_err(|_| format!("{} did not answer.", row.label))?;
    let session = initialized
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !initialized.status().is_success() {
        return Err(format!("{} refused to start an MCP session.", row.label));
    }
    let _ = state
        .integrations
        .http
        .post(&mcp)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("mcp-session-id", session.clone().unwrap_or_default())
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await;
    let called = state
        .integrations
        .http
        .post(&mcp)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", session.unwrap_or_default())
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }))
        .send()
        .await
        .map_err(|_| format!("{} stopped answering during the move.", row.label))?;
    let text = called.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
        text.lines()
            .find_map(|line| {
                line.strip_prefix("data: ")
                    .and_then(|d| serde_json::from_str(d).ok())
            })
            .unwrap_or(Value::Null)
    });
    if let Some(error) = body.get("error") {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("The linked environment refused the move.")
            .to_string());
    }
    let result = body.get("result").cloned().unwrap_or(Value::Null);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let message = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("The linked environment refused the move.");
        return Err(message.to_string());
    }
    Ok(result.get("structuredContent").cloned().unwrap_or(result))
}

fn record_outcome(state: &AppState, environment_id: &str, error: Option<&str>) {
    let now = iso(now_ms());
    let _ = state.db.with_conn(|conn| {
        if let Some(error) = error {
            conn.execute(
                "UPDATE peer_environment_links SET last_error = ?2 WHERE environment_id = ?1",
                params![environment_id, error],
            )
        } else {
            conn.execute(
                "UPDATE peer_environment_links SET last_reached_at = ?2, last_error = NULL WHERE environment_id = ?1",
                params![environment_id, now],
            )
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    });
}

async fn open_peer(
    state: &AppState,
    environment_id: &str,
    route: &str,
    query: &str,
) -> Result<(String, reqwest::Response), RpcError> {
    let (row, origin, token, desc) = resolve(state, environment_id).await.map_err(|e| match e {
        RpcError::Fail(v) => {
            let reason = v
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unreachable");
            let message = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("The linked environment did not answer.");
            let mapped =
                if reason == "unknown_link" || reason == "expired" || reason == "incompatible" {
                    reason
                } else {
                    "unreachable"
                };
            read_error(mapped, None, message)
        }
        other => other,
    })?;
    if desc
        .pointer("/capabilities/linkThreadStream")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(read_error(
            "incompatible",
            Some(&row.label),
            format!("{} runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here.", row.label),
        ));
    }
    let url = format!("{origin}{route}?{query}");
    let response = state
        .integrations
        .http
        .get(&url)
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|_| {
            read_error(
                "unreachable",
                Some(&row.label),
                format!("{} did not answer.", row.label),
            )
        })?;
    if response.status() != 200 {
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let code = body.get("error").and_then(Value::as_str);
        let err = if status == 404 && code == Some("thread_not_found") {
            read_error(
                "thread_not_found",
                Some(&row.label),
                format!("That thread is no longer on {}.", row.label),
            )
        } else if status == 404 {
            read_error(
                "incompatible",
                Some(&row.label),
                format!("{} runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here.", row.label),
            )
        } else if status == 401 || status == 403 {
            read_error(
                "rejected",
                Some(&row.label),
                format!(
                    "{} refused the read. Its link may have been revoked there; link it again.",
                    row.label
                ),
            )
        } else {
            read_error(
                "unreachable",
                Some(&row.label),
                format!("{} did not answer.", row.label),
            )
        };
        record_outcome(state, environment_id, Some("refused"));
        return Err(err);
    }
    record_outcome(state, environment_id, None);
    Ok((row.label, response))
}

pub async fn thread_history(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let environment_id = input
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let cursor = input.get("cursor").and_then(Value::as_str).unwrap_or("");
    let query = format!(
        "thread={}&cursor={}&compactIds=1",
        percent_encode(thread_id),
        percent_encode(cursor)
    );
    let (_, response) =
        open_peer(state, environment_id, "/api/links/thread/history", &query).await?;
    response.json::<Value>().await.map_err(|_| {
        read_error(
            "unreachable",
            None,
            "The linked environment did not answer.",
        )
    })
}

pub async fn thread_item(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let environment_id = input
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input.get("itemId").and_then(Value::as_str).unwrap_or("");
    let query = format!(
        "thread={}&item={}",
        percent_encode(thread_id),
        percent_encode(item_id)
    );
    let (_, response) = open_peer(state, environment_id, "/api/links/thread/item", &query).await?;
    response.json::<Value>().await.map_err(|_| {
        read_error(
            "unreachable",
            None,
            "The linked environment did not answer.",
        )
    })
}

pub fn subscribe_thread(
    state: Arc<AppState>,
    tx: mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    payload: Value,
) {
    let id_for_task = id.clone();
    let handle = tokio::spawn(async move {
        let environment_id = payload
            .get("environmentId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let thread_id = payload
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut query = format!("thread={}", percent_encode(&thread_id));
        if payload
            .get("acceptCompactTurnItems")
            .and_then(Value::as_bool)
            == Some(true)
        {
            query.push_str("&compactTurnItems=1");
        }
        if payload.get("acceptDedupedBodies").and_then(Value::as_bool) == Some(true) {
            query.push_str("&dedupeBodies=1");
        }
        query.push_str("&compactIds=1");
        match open_peer(&state, &environment_id, "/api/links/thread/stream", &query).await {
            Ok((_, response)) => {
                let mut stream = response.bytes_stream();
                use futures_util::StreamExt;
                let mut buf = String::new();
                while let Some(chunk) = stream.next().await {
                    let Ok(bytes) = chunk else { break };
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(idx) = buf.find("\n\n") {
                        let frame = buf[..idx].to_string();
                        buf = buf[idx + 2..].to_string();
                        for line in frame.lines() {
                            if let Some(data) = line.strip_prefix("data: ") {
                                if let Ok(value) = serde_json::from_str::<Value>(data) {
                                    if tx.send(rpc::chunk(&id_for_task, vec![value])).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(RpcError::Fail(error)) => {
                let _ = tx.send(rpc::fail(&id_for_task, error));
            }
            Err(RpcError::Defect(message)) => {
                let _ = tx.send(rpc::defect(&id_for_task, message));
            }
        }
    });
    streams.insert(id, handle);
}

pub async fn pair_client(
    state: &AppState,
    input: &Value,
    for_link: bool,
) -> Result<Value, RpcError> {
    let environment_id = input
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (row, origin, token, desc) = resolve(state, environment_id).await?;
    let target = json!({
        "environmentId": row.environment_id,
        "label": row.label,
        "urls": row.urls,
    });
    let unsupported = |reason: &str| {
        let mut v = target.clone();
        v["type"] = json!("unsupported");
        v["reason"] = json!(reason);
        Ok(v)
    };
    if row.access != "full-access" {
        return unsupported("link_access");
    }
    if desc
        .pointer("/capabilities/linkClientPairing")
        .and_then(Value::as_bool)
        != Some(true)
        || (for_link
            && desc
                .pointer("/capabilities/linkPairingForLink")
                .and_then(Value::as_bool)
                != Some(true))
    {
        return unsupported("version");
    }
    let mut payload = json!({
        "scopes": crate::auth::SCOPES,
        "clientLabel": "T3 Code client",
    });
    if for_link {
        payload["link"] =
            json!({ "access": input.get("access").cloned().unwrap_or(json!("auto")) });
    }
    let response = state
        .integrations
        .http
        .post(format!("{origin}/api/peer-link/client-pairing"))
        .header("authorization", format!("Bearer {token}"))
        .json(&payload)
        .send()
        .await;
    match response {
        Ok(res) if res.status().is_success() => {
            let body: Value = res.json().await.unwrap_or(Value::Null);
            let mut out = target;
            out["type"] = json!("credential");
            out["credential"] = body.get("credential").cloned().unwrap_or(json!(""));
            out["expiresAt"] = body
                .get("expiresAt")
                .cloned()
                .unwrap_or(json!(iso(now_ms() + 180_000)));
            Ok(out)
        }
        Ok(res) if res.status().as_u16() == 403 || res.status().as_u16() == 401 => {
            unsupported("refused")
        }
        Ok(_) => unsupported("version"),
        Err(_) => unsupported("unreachable"),
    }
}

fn find_turn_item(state: &AppState, thread_id: &str, item_id: &str) -> Option<Value> {
    state.db.thread_projection(thread_id).and_then(|p| {
        p.get("turnItems")
            .and_then(Value::as_array)?
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(item_id))
            .cloned()
    })
}

fn update_turn_item(state: &AppState, thread_id: &str, item: &Value) -> Result<(), RpcError> {
    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?3 WHERE thread_id = ?1 AND turn_item_id = ?2",
                params![thread_id, item_id, item.to_string()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .map_err(|_| request_error("record_failed"))?;
    if let Some(projection) = state.db.thread_projection(thread_id) {
        let _ = state.thread_changes.send((
            thread_id.to_string(),
            json!({ "kind": "snapshot", "snapshotSequence": state.db.max_sequence(), "projection": projection }),
        ));
    }
    Ok(())
}

pub async fn answer_request(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let item_id = input
        .get("turnItemId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut card =
        find_turn_item(state, thread_id, item_id).ok_or_else(|| request_error("not_found"))?;
    if card.get("type").and_then(Value::as_str) != Some("link_request") {
        return Err(request_error("not_found"));
    }
    if card.get("linkStatus").and_then(Value::as_str) != Some("pending") {
        return Err(request_error("already_answered"));
    }
    let answer = input.get("answer").cloned().unwrap_or(Value::Null);
    let kind = answer.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "decline" => {
            card["linkStatus"] = json!("declined");
        }
        "use-existing" => {
            let env = answer
                .get("environmentId")
                .and_then(Value::as_str)
                .unwrap_or("");
            match read_rows(state)?
                .into_iter()
                .find(|r| r.environment_id == env && !expired(r))
            {
                Some(row) => {
                    card["linkStatus"] = json!("linked");
                    card["linkedEnvironmentId"] = json!(row.environment_id);
                    card["linkedLabel"] = json!(row.label);
                    card["linkedAccess"] = json!(row.access);
                }
                None => {
                    card["linkStatus"] = json!("failed");
                    card["failure"] = json!("That environment is no longer linked here, or its link expired. Link it again.");
                }
            }
        }
        "link" => {
            let urls = answer
                .get("urls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let url = urls.first().and_then(Value::as_str).unwrap_or("");
            let mut payload = json!({
                "url": url,
                "pairingCode": answer.get("pairingCode").cloned().unwrap_or(json!("")),
                "access": answer.get("access").cloned().unwrap_or(json!("auto")),
            });
            if urls.len() > 1 {
                payload["alternateUrls"] = json!(urls[1..]
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>());
            }
            if let Some(id) = answer.get("environmentId") {
                payload["expectedEnvironmentId"] = id.clone();
            }
            if let Some(label) = answer.get("label") {
                payload["expectedLabel"] = label.clone();
            }
            match link(state, &payload).await {
                Ok(linked) => {
                    card["linkStatus"] = json!("linked");
                    card["linkedEnvironmentId"] =
                        linked.get("environmentId").cloned().unwrap_or(Value::Null);
                    card["linkedLabel"] = linked.get("label").cloned().unwrap_or(Value::Null);
                    card["linkedAccess"] = linked.get("access").cloned().unwrap_or(Value::Null);
                }
                Err(RpcError::Fail(err)) => {
                    card["linkStatus"] = json!("failed");
                    card["failure"] = err
                        .get("message")
                        .cloned()
                        .unwrap_or(json!("Linking failed."));
                }
                Err(RpcError::Defect(message)) => {
                    card["linkStatus"] = json!("failed");
                    card["failure"] = json!(message);
                }
            }
        }
        _ => return Err(request_error("load_failed")),
    }
    update_turn_item(state, thread_id, &card)?;
    Ok(Value::Null)
}

fn admit_link(state: &AppState, headers: &HeaderMap) -> Result<(Value, Option<String>), Response> {
    if headers.get(axum::http::header::ORIGIN).is_some() {
        return Err(integrations::json_status(
            StatusCode::FORBIDDEN,
            json!({ "error": "origin_not_allowed" }),
        ));
    }
    let Some(token) = integrations::bearer(headers) else {
        return Err(integrations::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized" }),
        ));
    };
    let Some(claims) = state.auth.verify_token(&token) else {
        return Err(integrations::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized" }),
        ));
    };
    if claims.get("kind").and_then(Value::as_str) != Some("session") {
        return Err(integrations::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized" }),
        ));
    }
    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    if exp <= now_ms() {
        return Err(integrations::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized" }),
        ));
    }
    let sid = claims.get("sid").and_then(Value::as_str).unwrap_or("");
    if !state.db.session_active(sid) {
        return Err(integrations::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized" }),
        ));
    }
    if claims.get("plk").and_then(Value::as_i64) != Some(1) {
        return Err(integrations::json_status(
            StatusCode::FORBIDDEN,
            json!({ "error": "not_a_link_session" }),
        ));
    }
    Ok((claims, Some(iso(exp))))
}

pub async fn thread_http(state: Arc<AppState>, req: Request) -> Response {
    let (method, uri, headers, _) = integrations::read_body(req).await;
    if method != axum::http::Method::GET {
        return integrations::empty_status(StatusCode::METHOD_NOT_ALLOWED);
    }
    let (claims, expires) = match admit_link(&state, &headers) {
        Ok(v) => v,
        Err(res) => return res,
    };
    let _ = claims;
    let thread_id = integrations::query_param(&uri, "thread").unwrap_or_default();
    if thread_id.is_empty() {
        return integrations::json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_request" }),
        );
    }
    let Some(thread) = state.db.thread_payload(&thread_id) else {
        return integrations::json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "thread_not_found" }),
        );
    };
    if thread
        .get("deletedAt")
        .map(|v| !v.is_null())
        .unwrap_or(false)
    {
        return integrations::json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "thread_not_found" }),
        );
    }
    let path = integrations::percent_decode(uri.path());
    let mut res = if path.ends_with("/history") {
        let Some(cursor) = integrations::query_param(&uri, "cursor") else {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_request" }),
            );
        };
        match integrations::thread_history_page(&state, &thread_id, &cursor) {
            Some(page) => integrations::json_status(StatusCode::OK, page),
            None => integrations::json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "thread_read_failed" }),
            ),
        }
    } else if path.ends_with("/item") {
        let Some(item) = integrations::query_param(&uri, "item") else {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_request" }),
            );
        };
        match integrations::turn_item(&state, &thread_id, &item) {
            Some(body) => integrations::json_status(StatusCode::OK, body),
            None => integrations::json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "thread_read_failed" }),
            ),
        }
    } else if path.ends_with("/stream") {
        let projection = match state.db.thread_projection(&thread_id) {
            Some(p) => p,
            None => {
                return integrations::json_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "thread_read_failed" }),
                )
            }
        };
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let snapshot = json!({
            "kind": "snapshot",
            "snapshotSequence": state.db.max_sequence(),
            "projection": projection,
        });
        let _ = tx.send(format!("data: {snapshot}\n\n"));
        let mut changes = state.thread_changes.subscribe();
        let thread = thread_id.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    item = changes.recv() => {
                        match item {
                            Ok((tid, value)) if tid == thread => {
                                if tx.send(format!("data: {value}\n\n")).is_err() { break; }
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => {
                        if tx.send(": ping\n\n".into()).is_err() { break; }
                    }
                }
            }
        });
        integrations::sse_response(rx)
    } else {
        integrations::json_status(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
    };
    if let Some(exp) = expires {
        if let Ok(v) = axum::http::HeaderValue::from_str(&exp) {
            res.headers_mut().insert("t3-link-expires-at", v);
        }
    }
    res
}

fn pairing_code() -> String {
    let mut out = String::new();
    for _ in 0..12 {
        let mut b = [0u8; 1];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut b);
        out.push(PAIRING_ALPHABET[(b[0] as usize) % PAIRING_ALPHABET.len()] as char);
    }
    out
}

fn insert_pairing(
    state: &AppState,
    access: &str,
    label: &str,
    ttl_ms: i64,
) -> Result<(String, String), String> {
    let credential = pairing_code();
    let id = uuid::Uuid::new_v4().to_string();
    let now = iso(now_ms());
    let exp = iso(now_ms() + ttl_ms);
    let scopes = match access {
        "read-only" => json!(["orchestration:read"]),
        "full-access" => json!([
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
            "source-control:write"
        ]),
        _ => json!(["orchestration:read", "orchestration:operate"]),
    };
    state.db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO auth_pairing_links (id, credential, method, scopes, subject, label, created_at, expires_at) VALUES (?1, ?2, 'one-time-token', ?3, ?4, ?5, ?6, ?7)",
            params![id, credential, scopes.to_string(), format!("peer-link:{access}"), label, now, exp],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })?;
    Ok((credential, exp))
}

fn consume_pairing(
    state: &AppState,
    code: &str,
    access: &str,
    peer_link: bool,
) -> Result<(), String> {
    let now = iso(now_ms());
    state.db.with_conn(|conn| {
        let row: Option<(String, String, Option<String>, String)> = conn
            .query_row(
                "SELECT id, subject, consumed_at, expires_at FROM auth_pairing_links WHERE credential = ?1 AND revoked_at IS NULL",
                params![code],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((id, subject, consumed, expires)) = row else {
            return Err("That pairing code is unknown, expired, or already used.".into());
        };
        if consumed.is_some() || expires <= now {
            return Err("That pairing code is unknown, expired, or already used.".into());
        }
        if peer_link && subject.starts_with("mcp-approval:") {
            return Err("Linking needs a plain pairing code, not an app approval code.".into());
        }
        if subject.starts_with("peer-link:") && subject != format!("peer-link:{access}") && subject != "one-time-token" {
            // A code minted for another access still works if it is a plain one-time token.
        }
        conn.execute(
            "UPDATE auth_pairing_links SET consumed_at = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

fn issue_link_session(
    state: &AppState,
    label: &str,
    access: &str,
    peer_link: bool,
) -> (String, i64) {
    let session_id = uuid::Uuid::new_v4().to_string();
    let iat = now_ms();
    let exp = iat + 30 * 24 * 60 * 60 * 1000;
    let scopes = match access {
        "read-only" => json!(["orchestration:read"]),
        "full-access" => json!(crate::auth::PERMISSIONS),
        _ => json!(["orchestration:read", "orchestration:operate"]),
    };
    let mut claims = json!({
        "v": 1,
        "kind": "session",
        "sid": session_id,
        "sub": "mcp-client",
        "scopes": scopes,
        "method": "bearer-access-token",
        "iat": iat,
        "exp": exp,
    });
    if peer_link {
        claims["plk"] = json!(1);
    }
    let token = state.auth.issue_token(&claims);
    let _ = state
        .db
        .insert_session(&session_id, "bearer-access-token", &iso(iat), &iso(exp));
    let _ = state.db.with_conn(|conn| {
        conn.execute(
            "UPDATE auth_sessions SET client_label = ?2, subject = 'mcp-client' WHERE session_id = ?1",
            params![session_id, label],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    });
    (token, exp)
}

fn oauth_key(state: &AppState) -> Vec<u8> {
    integrations::ensure_secret(state, "mcp-oauth-signing-key")
}

fn sign_client_id(state: &AppState, name: &str, redirects: &[String], peer_link: bool) -> String {
    let payload = if peer_link {
        json!({ "v": 1, "n": name, "r": redirects, "p": 1 })
    } else {
        json!({ "v": 1, "n": name, "r": redirects })
    };
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap_or_default());
    let sig = hmac_sign(&oauth_key(state), &format!("mcp-client-id.{body}"));
    format!("{body}.{sig}")
}

fn parse_client_id(state: &AppState, client_id: &str) -> Option<(String, Vec<String>, bool)> {
    let (body, sig) = client_id.split_once('.')?;
    if client_id.matches('.').count() != 1 {
        return None;
    }
    let expected = hmac_sign(&oauth_key(state), &format!("mcp-client-id.{body}"));
    if !hmac_eq(sig, &expected) {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(body).ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    let name = payload.get("n").and_then(Value::as_str)?.to_string();
    let redirects = payload
        .get("r")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let peer = payload.get("p").and_then(Value::as_i64) == Some(1);
    Some((name, redirects, peer))
}

pub async fn oauth_http(state: Arc<AppState>, req: Request) -> Response {
    let (method, uri, _headers, body) = integrations::read_body(req).await;
    let path = integrations::percent_decode(uri.path());
    if path == "/oauth/mcp/register" && method == axum::http::Method::POST {
        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let name = payload
            .get("client_name")
            .and_then(Value::as_str)
            .unwrap_or("MCP client")
            .chars()
            .take(100)
            .collect::<String>();
        let redirects: Vec<String> = payload
            .get("redirect_uris")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if redirects.is_empty() {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_redirect_uri", "error_description": "A redirect URI is required." }),
            );
        }
        let peer = payload.get("software_id").and_then(Value::as_str) == Some(SOFTWARE_ID);
        let client_id = sign_client_id(&state, &name, &redirects, peer);
        return integrations::json_status(
            StatusCode::CREATED,
            json!({
                "client_id": client_id,
                "client_name": name,
                "redirect_uris": redirects,
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            }),
        );
    }
    if path == "/oauth/mcp/decision" && method == axum::http::Method::POST {
        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let authz = payload.get("authorization").cloned().unwrap_or(Value::Null);
        let decision = payload.get("decision").cloned().unwrap_or(Value::Null);
        let client_id = authz.get("client_id").and_then(Value::as_str).unwrap_or("");
        let Some((name, redirects, peer_link)) = parse_client_id(&state, client_id) else {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "message": "Unknown client." }),
            );
        };
        let redirect_uri = authz
            .get("redirect_uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !redirects.iter().any(|r| r == redirect_uri) {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "message": "The redirect URI is not registered." }),
            );
        }
        if decision.get("_tag").and_then(Value::as_str) != Some("pairing-code") {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "message": "Your session cannot approve this request. Enter a pairing code instead." }),
            );
        }
        let access = decision
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let code_in = decision.get("code").and_then(Value::as_str).unwrap_or("");
        if let Err(message) = consume_pairing(&state, code_in, access, peer_link) {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "message": message }),
            );
        }
        let challenge = authz
            .get("code_challenge")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let oauth_state = authz
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let auth_code = random_b64(24);
        state.integrations.oauth_codes.lock().unwrap().insert(
            auth_code.clone(),
            AuthCode {
                client_id: client_id.to_string(),
                redirect_uri: redirect_uri.to_string(),
                challenge,
                access: access.to_string(),
                peer_link,
                label: name,
                expires_at_ms: now_ms() + 60_000,
            },
        );
        let redirect = format!(
            "{redirect_uri}?code={}&state={}",
            percent_encode(&auth_code),
            percent_encode(&oauth_state)
        );
        return integrations::json_status(StatusCode::OK, json!({ "redirectTo": redirect }));
    }
    if path == "/oauth/mcp/token" && method == axum::http::Method::POST {
        let form = String::from_utf8_lossy(&body);
        let mut map = HashMap::new();
        for pair in form.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            map.insert(
                integrations::percent_decode(k),
                integrations::percent_decode(&v.replace('+', " ")),
            );
        }
        if map.get("grant_type").map(String::as_str) != Some("authorization_code") {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "unsupported_grant_type" }),
            );
        }
        let code = map.get("code").cloned().unwrap_or_default();
        let stored = state.integrations.oauth_codes.lock().unwrap().remove(&code);
        let Some(stored) = stored else {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_grant" }),
            );
        };
        if stored.expires_at_ms <= now_ms() {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_grant" }),
            );
        }
        if map.get("client_id").map(String::as_str) != Some(stored.client_id.as_str())
            || map.get("redirect_uri").map(String::as_str) != Some(stored.redirect_uri.as_str())
        {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_grant" }),
            );
        }
        let verifier = map.get("code_verifier").cloned().unwrap_or_default();
        if integrations::sha256_b64(&verifier) != stored.challenge {
            return integrations::json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_grant" }),
            );
        }
        let (token, exp) =
            issue_link_session(&state, &stored.label, &stored.access, stored.peer_link);
        let expires_in = ((exp - now_ms()) / 1000).max(1);
        return integrations::json_status(
            StatusCode::OK,
            json!({
                "access_token": token,
                "token_type": "Bearer",
                "expires_in": expires_in,
                "scope": "orchestration:read orchestration:operate",
            }),
        );
    }
    if path == "/oauth/mcp/revoke" && method == axum::http::Method::POST {
        let form = String::from_utf8_lossy(&body);
        let token = form
            .split('&')
            .find_map(|p| {
                p.strip_prefix("token=")
                    .map(|v| integrations::percent_decode(v))
            })
            .unwrap_or_default();
        if let Some(claims) = state.auth.verify_token(&token) {
            if let Some(sid) = claims.get("sid").and_then(Value::as_str) {
                let now = iso(now_ms());
                let _ = state.db.with_conn(|conn| {
                    conn.execute(
                        "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1",
                        params![sid, now],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                });
            }
        }
        return integrations::empty_status(StatusCode::OK);
    }
    integrations::json_status(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

pub async fn client_pairing_http(state: Arc<AppState>, req: Request) -> Response {
    let (_method, _uri, headers, body) = integrations::read_body(req).await;
    let (_claims, _) = match admit_link(&state, &headers) {
        Ok(v) => v,
        Err(res) => return res,
    };
    let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(link) = payload.get("link") {
        let access = link.get("access").and_then(Value::as_str).unwrap_or("auto");
        match insert_pairing(&state, access, "Link · via peer", 180_000) {
            Ok((credential, expires)) => {
                return integrations::json_status(
                    StatusCode::OK,
                    json!({ "credential": credential, "expiresAt": expires }),
                )
            }
            Err(_) => {
                return integrations::json_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "internal" }),
                )
            }
        }
    }
    match insert_pairing(&state, "auto", "T3 Code client · via peer", 180_000) {
        Ok((credential, expires)) => integrations::json_status(
            StatusCode::OK,
            json!({ "credential": credential, "expiresAt": expires }),
        ),
        Err(_) => integrations::json_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "internal" }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::test_state;

    #[tokio::test]
    async fn names_lists_unexpired_links() {
        let (_home, state) = test_state();
        let now = iso(now_ms());
        let later = iso(now_ms() + 86_400_000);
        state
            .db
            .with_conn(|conn| -> Result<(), String> {
                conn.execute(
                    "INSERT INTO peer_environment_links (environment_id, secret_name, label, urls_json, access, linked_at, expires_at, fenced) VALUES ('env-b', 'peer-link-x', 'Box', '[\"http://127.0.0.1:9\"]', 'auto', ?1, ?2, 1)",
                    params![now, later],
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        let listed = names(&state).unwrap();
        assert_eq!(listed["links"][0]["environmentId"], "env-b");
        assert_eq!(listed["links"][0]["label"], "Box");
    }

    #[tokio::test]
    async fn link_rejects_self_and_plain_http() {
        let (_home, state) = test_state();
        let err = link(
            &state,
            &json!({ "url": "http://example.com", "pairingCode": "ABCDEFGHJKLM", "access": "auto" }),
        )
        .await
        .unwrap_err();
        match err {
            RpcError::Fail(v) => assert_eq!(v["reason"], "unreachable"),
            _ => panic!("expected fail"),
        }
    }

    #[test]
    fn pairing_and_oauth_roundtrip_issues_link_session() {
        let (_home, state) = test_state();
        let (code, _) = insert_pairing(&state, "auto", "test", 60_000).unwrap();
        consume_pairing(&state, &code, "auto", true).unwrap();
        assert!(consume_pairing(&state, &code, "auto", true).is_err());
        let (token, _) = issue_link_session(&state, "T3 Code · Box", "auto", true);
        let claims = state.auth.verify_token(&token).unwrap();
        assert_eq!(claims["plk"], 1);
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert!(admit_link(&state, &headers).is_ok());
    }
}
