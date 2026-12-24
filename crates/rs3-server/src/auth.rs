use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

type HmacSha256 = Hmac<Sha256>;

pub const PERMISSIONS: [&str; 17] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
    "relay:configure",
];

pub const SCOPES: [&str; 7] = [
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

pub const STANDARD_CLIENT_SCOPES: [&str; 16] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

pub const ADMINISTRATIVE_CLIENT_SCOPES: [&str; 17] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
    "relay:configure",
];

pub const GRANT_SCOPES: [&str; 17] = ADMINISTRATIVE_CLIENT_SCOPES;

pub const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
pub const TICKET_TTL_MS: i64 = 5 * 60 * 1000;
pub const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
pub const RENEWABLE_ACCESS_TOKEN_TTL_MS: i64 = 60 * 60 * 1000;
pub const MCP_CLIENT_SESSION_TTL_MS: i64 = SESSION_TTL_MS;
pub const PAIRING_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LENGTH: usize = 12;
pub const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
pub const PEER_LINK_PAIRING_SUBJECT_PREFIX: &str = "mcp-approval:peer-link:";
pub const MCP_CLIENT_SUBJECT: &str = "mcp-client";
pub const CLOUD_CONNECT_SUBJECT: &str = "cloud-connect";
pub const PAIRING_LINK_SUBJECT: &str = "one-time-token";

#[derive(Clone)]
pub struct Session {
    pub session_id: String,
    pub method: String,
    pub expires_at_ms: i64,
    pub subject: String,
    pub scopes: Vec<String>,
    pub proof_key_thumbprint: Option<String>,
    pub peer_link: bool,
    pub runtime_mode_ceiling: Option<String>,
    pub label: Option<String>,
}

impl Session {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
}

struct Ticket {
    session_id: String,
    expires_at_ms: i64,
    audience: Option<String>,
    proof_key_thumbprint: Option<String>,
}

pub struct Auth {
    key: Vec<u8>,
    bootstrap_token: Option<String>,
    tickets: Mutex<HashMap<String, Ticket>>,
    dpop_jtis: Mutex<HashMap<String, i64>>,
    other_session_revocations: Mutex<u64>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl Auth {
    pub fn load(t3_home: &Path, bootstrap_token: Option<String>) -> Result<Self, String> {
        let dir = t3_home.join("secrets");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create secrets dir {}: {e}", dir.display()))?;
        let path = dir.join("server-signing-key.bin");
        let key = match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            _ => {
                let mut bytes = vec![0u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                std::fs::write(&path, &bytes)
                    .map_err(|e| format!("cannot write signing key {}: {e}", path.display()))?;
                bytes
            }
        };
        Ok(Self {
            key,
            bootstrap_token,
            tickets: Mutex::new(HashMap::new()),
            dpop_jtis: Mutex::new(HashMap::new()),
            other_session_revocations: Mutex::new(0),
        })
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("hmac key");
        mac.update(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    pub fn issue_token(&self, claims: &Value) -> String {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap_or_default());
        let sig = self.sign(&payload);
        format!("{payload}.{sig}")
    }

    /// Verifies signature and returns the decoded claims.
    pub fn verify_token(&self, token: &str) -> Option<Value> {
        let mut parts = token.split('.');
        let payload = parts.next()?;
        let signature = parts.next()?;
        if parts.next().is_some() || payload.is_empty() || signature.is_empty() {
            return None;
        }
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(payload.as_bytes());
        let sig = URL_SAFE_NO_PAD.decode(signature).ok()?;
        mac.verify_slice(&sig).ok()?;
        let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn check_bootstrap(&self, credential: &str) -> bool {
        match &self.bootstrap_token {
            Some(expected) if !expected.is_empty() => {
                constant_time_eq(expected.as_bytes(), credential.as_bytes())
            }
            _ => false,
        }
    }

    pub fn new_session(&self, method: &str) -> (Session, String) {
        self.issue_session(IssueSession {
            method,
            subject: "desktop-bootstrap",
            scopes: PERMISSIONS.iter().map(|s| s.to_string()).collect(),
            proof_key_thumbprint: None,
            ttl_ms: SESSION_TTL_MS,
            peer_link: false,
            runtime_mode_ceiling: None,
            label: None,
            renewable: false,
        })
    }

    pub fn issue_session(&self, input: IssueSession<'_>) -> (Session, String) {
        let session_id = uuid::Uuid::new_v4().to_string();
        let iat = now_ms();
        let exp = iat + input.ttl_ms;
        let mut claims = json!({
            "v": 1,
            "kind": "session",
            "sid": session_id,
            "sub": input.subject,
            "scopes": input.scopes,
            "method": input.method,
            "iat": iat,
            "exp": exp,
        });
        if let Some(jkt) = input.proof_key_thumbprint {
            claims["jkt"] = json!(jkt);
        }
        if let Some(rtc) = input.runtime_mode_ceiling {
            claims["rtc"] = json!(rtc);
        }
        if input.peer_link {
            claims["plk"] = json!(1);
        }
        if input.renewable {
            claims["rnw"] = json!(1);
        }
        let token = self.issue_token(&claims);
        (
            Session {
                session_id,
                method: input.method.to_string(),
                expires_at_ms: exp,
                subject: input.subject.to_string(),
                scopes: input.scopes,
                proof_key_thumbprint: input.proof_key_thumbprint.map(str::to_string),
                peer_link: input.peer_link,
                runtime_mode_ceiling: input.runtime_mode_ceiling.map(str::to_string),
                label: input.label.map(str::to_string),
            },
            token,
        )
    }

    /// Returns the session described by a valid, unexpired session token.
    pub fn session_from_token(&self, token: &str, db: &crate::db::Database) -> Option<Session> {
        let claims = self.verify_token(token)?;
        self.session_from_claims(&claims, db, false)
    }

    pub fn session_from_token_allow_expired(
        &self,
        token: &str,
        db: &crate::db::Database,
    ) -> Option<Session> {
        let claims = self.verify_token(token)?;
        self.session_from_claims(&claims, db, true)
    }

    fn session_from_claims(
        &self,
        claims: &Value,
        db: &crate::db::Database,
        allow_expired: bool,
    ) -> Option<Session> {
        if claims.get("kind").and_then(Value::as_str) != Some("session") {
            return None;
        }
        let exp = claims.get("exp").and_then(Value::as_i64)?;
        if !allow_expired && exp <= now_ms() {
            return None;
        }
        let sid = claims.get("sid").and_then(Value::as_str)?.to_string();
        if !db.session_active(&sid) {
            return None;
        }
        let scopes = claims
            .get("scopes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| PERMISSIONS.iter().map(|s| s.to_string()).collect());
        Some(Session {
            session_id: sid,
            method: claims
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("browser-session-cookie")
                .to_string(),
            expires_at_ms: exp,
            subject: claims
                .get("sub")
                .and_then(Value::as_str)
                .unwrap_or("desktop-bootstrap")
                .to_string(),
            scopes,
            proof_key_thumbprint: claims
                .get("jkt")
                .and_then(Value::as_str)
                .map(str::to_string),
            peer_link: claims.get("plk").and_then(Value::as_i64) == Some(1),
            runtime_mode_ceiling: claims
                .get("rtc")
                .and_then(Value::as_str)
                .map(str::to_string),
            label: None,
        })
    }

    pub fn issue_ticket(&self, session_id: &str) -> (String, i64) {
        self.issue_ticket_for(session_id, None, None)
    }

    pub fn issue_ticket_for(
        &self,
        session_id: &str,
        audience: Option<&str>,
        proof_key_thumbprint: Option<&str>,
    ) -> (String, i64) {
        let iat = now_ms();
        let exp = iat + TICKET_TTL_MS;
        let mut claims = json!({
            "v": 1,
            "kind": "websocket",
            "sid": session_id,
            "iat": iat,
            "exp": exp,
        });
        if let Some(aud) = audience {
            claims["aud"] = json!(aud);
        }
        if let Some(jkt) = proof_key_thumbprint {
            claims["jkt"] = json!(jkt);
        }
        let ticket = self.issue_token(&claims);
        let mut tickets = self.tickets.lock().unwrap();
        let now = now_ms();
        tickets.retain(|_, t| t.expires_at_ms > now);
        tickets.insert(
            ticket.clone(),
            Ticket {
                session_id: session_id.to_string(),
                expires_at_ms: exp,
                audience: audience.map(str::to_string),
                proof_key_thumbprint: proof_key_thumbprint.map(str::to_string),
            },
        );
        (ticket, exp)
    }

    /// Accepts tickets issued by this process, and signed websocket tokens
    /// issued by a previous run with the same signing key.
    pub fn check_ticket(&self, ticket: &str) -> bool {
        self.ticket_session(ticket).is_some()
    }

    pub fn ticket_session_id(&self, ticket: &str) -> Option<String> {
        self.ticket_session(ticket).map(|(sid, _, _)| sid)
    }

    pub fn ticket_session(&self, ticket: &str) -> Option<(String, Option<String>, Option<String>)> {
        if let Some(t) = self.tickets.lock().unwrap().get(ticket) {
            if t.expires_at_ms > now_ms() {
                return Some((
                    t.session_id.clone(),
                    t.audience.clone(),
                    t.proof_key_thumbprint.clone(),
                ));
            }
        }
        let claims = self.verify_token(ticket)?;
        let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
        if claims.get("kind").and_then(Value::as_str) != Some("websocket") || exp <= now_ms() {
            return None;
        }
        let sid = claims
            .get("sid")
            .or_else(|| claims.get("sessionId"))
            .and_then(Value::as_str)?
            .to_string();
        Some((
            sid,
            claims
                .get("aud")
                .and_then(Value::as_str)
                .map(str::to_string),
            claims
                .get("jkt")
                .and_then(Value::as_str)
                .map(str::to_string),
        ))
    }

    pub fn consume_dpop_jti(&self, jti: &str) -> bool {
        let mut map = self.dpop_jtis.lock().unwrap();
        let now = now_ms();
        map.retain(|_, exp| *exp > now);
        if map.contains_key(jti) {
            return false;
        }
        map.insert(jti.to_string(), now + 10 * 60 * 1000);
        true
    }

    pub fn other_session_revocation_count(&self) -> u64 {
        *self.other_session_revocations.lock().unwrap()
    }

    pub fn bump_other_session_revocations(&self) {
        *self.other_session_revocations.lock().unwrap() += 1;
    }

    pub fn claims_renewable(token: &str, auth: &Auth) -> bool {
        auth.verify_token(token)
            .and_then(|c| c.get("rnw").and_then(Value::as_i64))
            == Some(1)
    }
}

pub struct IssueSession<'a> {
    pub method: &'a str,
    pub subject: &'a str,
    pub scopes: Vec<String>,
    pub proof_key_thumbprint: Option<&'a str>,
    pub ttl_ms: i64,
    pub peer_link: bool,
    pub runtime_mode_ceiling: Option<&'a str>,
    pub label: Option<&'a str>,
    pub renewable: bool,
}

pub fn generate_pairing_code() -> String {
    let limit = (256 / PAIRING_CODE_ALPHABET.len()) * PAIRING_CODE_ALPHABET.len();
    let mut credential = String::new();
    while credential.len() < PAIRING_CODE_LENGTH {
        let mut bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut bytes);
        for byte in bytes {
            if (byte as usize) >= limit {
                continue;
            }
            credential
                .push(PAIRING_CODE_ALPHABET[byte as usize % PAIRING_CODE_ALPHABET.len()] as char);
            if credential.len() == PAIRING_CODE_LENGTH {
                return credential;
            }
        }
    }
    credential
}

pub fn mcp_client_scopes(access: &str) -> Vec<String> {
    match access {
        "read-only" => vec!["orchestration:read".into()],
        "full-access" => vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
            "settings:write".into(),
            "source-control:write".into(),
        ],
        _ => vec!["orchestration:read".into(), "orchestration:operate".into()],
    }
}

pub fn mcp_approval_code(access: &str, token: &str) -> String {
    let prefix = match access {
        "read-only" => "READ",
        "approval-required" => "SUPERVISED",
        "auto-accept-edits" => "EDITS",
        "auto" => "AUTO",
        "full-access" => "FULL",
        _ => "AUTO",
    };
    format!("{prefix}-{token}")
}

pub fn parse_mcp_approval_code(code: &str) -> Option<(String, String)> {
    let trimmed = code.trim();
    let (prefix, rest) = trimmed.split_once('-')?;
    let access = match prefix.to_ascii_uppercase().as_str() {
        "READ" => "read-only",
        "SUPERVISED" => "approval-required",
        "EDITS" => "auto-accept-edits",
        "AUTO" => "auto",
        "FULL" => "full-access",
        _ => return None,
    };
    if rest.len() != PAIRING_CODE_LENGTH
        || !rest
            .chars()
            .all(|c| PAIRING_CODE_ALPHABET.contains(&(c.to_ascii_uppercase() as u8)))
    {
        return None;
    }
    Some((
        access.into(),
        mcp_approval_code(access, &rest.to_ascii_uppercase()),
    ))
}

pub fn normalize_pairing_credential(credential: &str) -> String {
    let compact: String = credential
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if compact.len() == PAIRING_CODE_LENGTH
        && compact
            .chars()
            .all(|c| PAIRING_CODE_ALPHABET.contains(&(c.to_ascii_uppercase() as u8)))
    {
        return compact.to_ascii_uppercase();
    }
    parse_mcp_approval_code(credential)
        .map(|(_, code)| code)
        .unwrap_or_else(|| credential.to_string())
}

pub fn parse_oauth_scope(value: &str) -> Option<Vec<String>> {
    if value.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for scope in value.split(' ') {
        if scope.is_empty()
            || !scope
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b'"' && b != b'\\')
        {
            return None;
        }
        if !out.iter().any(|s| s == scope) {
            out.push(scope.to_string());
        }
    }
    Some(out)
}

pub fn encode_oauth_scope(scopes: &[String]) -> String {
    scopes.join(" ")
}

pub fn legacy_scopes(scopes: &[String]) -> Vec<String> {
    const LEGACY: [&str; 8] = [
        "orchestration:read",
        "orchestration:operate",
        "terminal:operate",
        "review:write",
        "access:read",
        "access:write",
        "relay:read",
        "relay:write",
    ];
    scopes
        .iter()
        .filter(|s| LEGACY.contains(&s.as_str()))
        .cloned()
        .collect()
}

pub fn scope_required_response(required: &str) -> (String, String) {
    let required_scope = if required == "relay:configure" {
        "relay:write"
    } else {
        match required {
            "filesystem:read" | "diagnostics:read" => "orchestration:read",
            "settings:write"
            | "providers:manage"
            | "environment:maintain"
            | "preview:operate"
            | "source-control:write"
            | "filesystem:write" => "orchestration:operate",
            "terminal:read" => "terminal:operate",
            other => other,
        }
    };
    (required_scope.to_string(), required.to_string())
}

pub fn is_grant_scope(scope: &str) -> bool {
    GRANT_SCOPES.contains(&scope)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> Auth {
        Auth {
            key: vec![7u8; 32],
            bootstrap_token: Some("boot".into()),
            tickets: Mutex::new(HashMap::new()),
            dpop_jtis: Mutex::new(HashMap::new()),
            other_session_revocations: Mutex::new(0),
        }
    }

    #[test]
    fn signs_and_verifies() {
        let a = auth();
        let token = a.issue_token(&json!({"kind": "session", "sid": "x"}));
        let claims = a.verify_token(&token).unwrap();
        assert_eq!(claims["sid"], "x");
        let tampered = format!("{token}x");
        assert!(a.verify_token(&tampered).is_none());
    }

    #[test]
    fn bootstrap_check() {
        let a = auth();
        assert!(a.check_bootstrap("boot"));
        assert!(!a.check_bootstrap("other"));
    }

    #[test]
    fn tickets() {
        let a = auth();
        let (t, _) = a.issue_ticket("sid");
        assert_eq!(a.ticket_session_id(&t).as_deref(), Some("sid"));
        assert!(a.ticket_session_id("nope").is_none());
    }
}
