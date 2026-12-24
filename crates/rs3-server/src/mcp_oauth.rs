use crate::auth::now_ms;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const AUTHORIZATION_CODE_TTL_MS: i64 = 60_000;
const MAX_CLIENT_NAME_LENGTH: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 512;
const MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS: usize = 5;
const MAX_CLIENT_ID_LENGTH: usize = 10_240;
const DEFAULT_CLIENT_NAME: &str = "MCP client";
const MCP_PEER_LINK_SOFTWARE_ID: &str = "t3code-peer-link";

#[derive(Clone)]
pub struct McpClient {
    pub client_id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub peer_link: bool,
}

#[derive(Clone)]
pub struct AuthorizationRequest {
    pub client: McpClient,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub state: Option<String>,
    pub resource: String,
    pub issuer: String,
}

#[derive(Clone)]
struct PendingCode {
    client_id: String,
    client_name: String,
    peer_link: bool,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    access: String,
    approved_at_revocation_count: u64,
    expires_at_ms: i64,
}

pub struct McpOAuth {
    key: Vec<u8>,
    codes: Mutex<HashMap<String, PendingCode>>,
}

pub enum AuthzError {
    Page(String),
    Redirect {
        error: &'static str,
        description: String,
        redirect_uri: String,
        state: Option<String>,
    },
}

impl McpOAuth {
    pub fn load(t3_home: &std::path::Path) -> Result<Self, String> {
        let dir = t3_home.join("secrets");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("mcp-oauth-signing-key.bin");
        let key = match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            _ => {
                let mut bytes = vec![0u8; 32];
                rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
                std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
                bytes
            }
        };
        Ok(Self {
            key,
            codes: Mutex::new(HashMap::new()),
        })
    }

    fn sign(&self, domain: &str, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("hmac key");
        mac.update(format!("{domain}.{payload}").as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn verify(&self, domain: &str, payload: &str, signature: &str) -> bool {
        let expected = self.sign(domain, payload);
        expected.len() == signature.len()
            && expected
                .bytes()
                .zip(signature.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }

    pub fn register(&self, metadata: &Value) -> Result<Value, Value> {
        let raw_name = metadata
            .get("client_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = if raw_name.is_empty() {
            DEFAULT_CLIENT_NAME.to_string()
        } else {
            raw_name.chars().take(MAX_CLIENT_NAME_LENGTH).collect()
        };
        let redirect_uris: Vec<String> = metadata
            .get("redirect_uris")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(json!({
                "error": "invalid_redirect_uri",
                "error_description": format!("Register between 1 and {MAX_REDIRECT_URIS} redirect URIs."),
            }));
        }
        if !redirect_uris
            .iter()
            .all(|uri| parse_redirect(uri).is_some())
        {
            return Err(json!({
                "error": "invalid_redirect_uri",
                "error_description": "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1].",
            }));
        }
        let peer_link =
            metadata.get("software_id").and_then(Value::as_str) == Some(MCP_PEER_LINK_SOFTWARE_ID);
        let payload = if peer_link {
            json!({ "v": 1, "n": name, "r": redirect_uris, "p": 1 })
        } else {
            json!({ "v": 1, "n": name, "r": redirect_uris })
        };
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap_or_default());
        let client_id = format!("{body}.{}", self.sign("mcp-client-id", &body));
        if redirect_uris.len() > MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS
            && client_id.len() > MAX_CLIENT_ID_LENGTH
        {
            return Err(json!({
                "error": "invalid_redirect_uri",
                "error_description": "Redirect URIs are too long to fit in an authorization request.",
            }));
        }
        Ok(json!({
            "client_id": client_id,
            "client_name": name,
            "redirect_uris": redirect_uris,
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
    }

    pub fn parse_client_id(&self, client_id: &str) -> Option<McpClient> {
        let mut parts = client_id.split('.');
        let body = parts.next()?;
        let signature = parts.next()?;
        if parts.next().is_some() || body.is_empty() || signature.is_empty() {
            return None;
        }
        if !self.verify("mcp-client-id", body, signature) {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(body).ok()?;
        let payload: Value = serde_json::from_slice(&bytes).ok()?;
        if payload.get("v").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        Some(McpClient {
            client_id: client_id.to_string(),
            name: payload.get("n")?.as_str()?.to_string(),
            redirect_uris: payload
                .get("r")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            peer_link: payload.get("p").and_then(Value::as_i64) == Some(1),
        })
    }

    pub fn validate_authorization(
        &self,
        issuer: &str,
        resource: &str,
        request: &Value,
    ) -> Result<AuthorizationRequest, AuthzError> {
        let client = self
            .parse_client_id(
                request
                    .get("client_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
            .ok_or_else(|| {
                AuthzError::Page(
                    "This sign-in link names an unknown app. Start the sign-in again from it."
                        .into(),
                )
            })?;
        let redirect_uri = request
            .get("redirect_uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        if redirect_uri.is_empty()
            || !client
                .redirect_uris
                .iter()
                .any(|registered| redirect_matches(registered, redirect_uri))
        {
            return Err(AuthzError::Page(
                "This sign-in link sends you to an address the app did not register.".into(),
            ));
        }
        let state = request
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_string);
        let fail = |error: &'static str, description: &str| AuthzError::Redirect {
            error,
            description: description.into(),
            redirect_uri: redirect_uri.to_string(),
            state: state.clone(),
        };
        if request.get("response_type").and_then(Value::as_str) != Some("code") {
            return Err(fail(
                "unsupported_response_type",
                "Only response_type=code is supported.",
            ));
        }
        let code_challenge = request
            .get("code_challenge")
            .and_then(Value::as_str)
            .unwrap_or("");
        if request.get("code_challenge_method").and_then(Value::as_str) != Some("S256")
            || !is_code_challenge(code_challenge)
        {
            return Err(fail(
                "invalid_request",
                "PKCE with code_challenge_method=S256 is required.",
            ));
        }
        if !same_resource(resource, request.get("resource").and_then(Value::as_str)) {
            return Err(fail(
                "invalid_target",
                &format!("This server only issues tokens for {resource}."),
            ));
        }
        Ok(AuthorizationRequest {
            client,
            redirect_uri: redirect_uri.to_string(),
            code_challenge: code_challenge.to_string(),
            state,
            resource: resource.to_string(),
            issuer: issuer.to_string(),
        })
    }

    pub fn csrf_token(&self, holder: &str, authorization: &AuthorizationRequest) -> String {
        self.sign(
            "mcp-csrf",
            &serde_json::to_string(&json!([
                holder,
                authorization.client.client_id,
                authorization.redirect_uri,
                authorization.code_challenge
            ]))
            .unwrap_or_default(),
        )
    }

    pub fn mint_code(
        &self,
        authorization: &AuthorizationRequest,
        access: &str,
        approved_at_revocation_count: u64,
    ) -> String {
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let now = now_ms();
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|_, pending| pending.expires_at_ms > now);
        codes.insert(
            code.clone(),
            PendingCode {
                client_id: authorization.client.client_id.clone(),
                client_name: authorization.client.name.clone(),
                peer_link: authorization.client.peer_link,
                redirect_uri: authorization.redirect_uri.clone(),
                code_challenge: authorization.code_challenge.clone(),
                resource: authorization.resource.clone(),
                access: access.to_string(),
                approved_at_revocation_count,
                expires_at_ms: now + AUTHORIZATION_CODE_TTL_MS,
            },
        );
        code
    }

    pub fn deny_redirect(authorization: &AuthorizationRequest) -> String {
        redirect_with(
            &authorization.redirect_uri,
            &[("error", "access_denied"), ("iss", &authorization.issuer)],
            authorization.state.as_deref(),
        )
    }

    pub fn success_redirect(authorization: &AuthorizationRequest, code: &str) -> String {
        redirect_with(
            &authorization.redirect_uri,
            &[("code", code), ("iss", &authorization.issuer)],
            authorization.state.as_deref(),
        )
    }

    pub fn take_code(
        &self,
        code: &str,
    ) -> Option<(
        String,
        String,
        bool,
        String,
        String,
        String,
        String,
        u64,
        i64,
    )> {
        let pending = self.codes.lock().unwrap().remove(code)?;
        Some((
            pending.client_id,
            pending.client_name,
            pending.peer_link,
            pending.redirect_uri,
            pending.code_challenge,
            pending.resource,
            pending.access,
            pending.approved_at_revocation_count,
            pending.expires_at_ms,
        ))
    }
}

pub fn request_urls(host: &str, proto: &str) -> (String, String) {
    let origin = format!("{proto}://{host}");
    (origin.clone(), format!("{origin}/mcp"))
}

pub fn protected_resource_metadata(resource: &str, issuer: &str) -> Value {
    json!({
        "resource": resource,
        "authorization_servers": [issuer],
        "scopes_supported": ["orchestration:read", "orchestration:operate"],
        "bearer_methods_supported": ["header"],
        "resource_name": "T3 Code",
    })
}

pub fn authorization_server_metadata(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/mcp/authorize"),
        "token_endpoint": format!("{issuer}/oauth/mcp/token"),
        "registration_endpoint": format!("{issuer}/oauth/mcp/register"),
        "revocation_endpoint": format!("{issuer}/oauth/mcp/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["orchestration:read", "orchestration:operate"],
        "authorization_response_iss_parameter_supported": true,
    })
}

pub fn redirect_for_error(error: &AuthzError, issuer: &str) -> Option<String> {
    match error {
        AuthzError::Redirect {
            error,
            description,
            redirect_uri,
            state,
        } => Some(redirect_with(
            redirect_uri,
            &[
                ("error", error),
                ("error_description", description),
                ("iss", issuer),
            ],
            state.as_deref(),
        )),
        AuthzError::Page(_) => None,
    }
}

pub fn render_error_page(description: &str) -> String {
    let escaped = description
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\" /><title>Sign-in failed</title></head><body><main><h1>This sign-in cannot continue</h1><p>{escaped}</p><p>Close this page and start the sign-in again from your agent.</p></main></body></html>"
    )
}

pub fn pkce_verifies(verifier: &str, challenge: &str) -> bool {
    if !is_code_verifier(verifier) {
        return false;
    }
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest) == challenge
}

fn parse_redirect(value: &str) -> Option<Url> {
    if value.len() > MAX_REDIRECT_URI_LENGTH || value.contains('#') {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let allowed = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if allowed && url.username().is_empty() && url.password().is_none() {
        Some(url)
    } else {
        None
    }
}

fn redirect_matches(registered: &str, presented: &str) -> bool {
    let Some(left) = parse_redirect(registered) else {
        return false;
    };
    let Some(right) = parse_redirect(presented) else {
        return false;
    };
    if left.scheme() == "https" || right.scheme() == "https" {
        return left.as_str() == right.as_str();
    }
    left.host_str() == right.host_str()
        && left.path() == right.path()
        && left.query() == right.query()
}

fn same_resource(resource: &str, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return true;
    };
    if presented.contains('#') || presented.contains('?') {
        return false;
    }
    let Ok(url) = Url::parse(presented) else {
        return false;
    };
    if url.query().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let path = url.path().trim_end_matches('/');
    format!("{}{path}", url.origin().ascii_serialization()) == resource
}

fn is_code_challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_code_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn redirect_with(redirect_uri: &str, params: &[(&str, &str)], state: Option<&str>) -> String {
    let mut url =
        Url::parse(redirect_uri).unwrap_or_else(|_| Url::parse("http://localhost").unwrap());
    for (k, v) in params {
        url.query_pairs_mut().append_pair(k, v);
    }
    if let Some(state) = state {
        url.query_pairs_mut().append_pair("state", state);
    }
    url.to_string()
}

pub fn origin_from_headers(
    headers: &axum::http::HeaderMap,
    fallback_host: &str,
) -> (String, String) {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(fallback_host);
    request_urls(host, proto)
}
