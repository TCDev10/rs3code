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

pub const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const TICKET_TTL_MS: i64 = 5 * 60 * 1000;

pub struct Session {
    pub session_id: String,
    pub method: String,
    pub expires_at_ms: i64,
}

struct Ticket {
    session_id: String,
    expires_at_ms: i64,
}

pub struct Auth {
    key: Vec<u8>,
    bootstrap_token: Option<String>,
    tickets: Mutex<HashMap<String, Ticket>>,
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
            Some(expected) if !expected.is_empty() => constant_time_eq(expected.as_bytes(), credential.as_bytes()),
            _ => false,
        }
    }

    pub fn new_session(&self, method: &str) -> (Session, String) {
        let session_id = uuid::Uuid::new_v4().to_string();
        let iat = now_ms();
        let exp = iat + SESSION_TTL_MS;
        let claims = json!({
            "v": 1,
            "kind": "session",
            "sid": session_id,
            "sub": "desktop-bootstrap",
            "scopes": PERMISSIONS,
            "method": method,
            "iat": iat,
            "exp": exp,
        });
        let token = self.issue_token(&claims);
        (
            Session {
                session_id,
                method: method.to_string(),
                expires_at_ms: exp,
            },
            token,
        )
    }

    /// Returns the session described by a valid, unexpired session token.
    pub fn session_from_token(&self, token: &str, db: &crate::db::Database) -> Option<Session> {
        let claims = self.verify_token(token)?;
        if claims.get("kind").and_then(Value::as_str) != Some("session") {
            return None;
        }
        let exp = claims.get("exp").and_then(Value::as_i64)?;
        if exp <= now_ms() {
            return None;
        }
        let sid = claims.get("sid").and_then(Value::as_str)?.to_string();
        if !db.session_active(&sid) {
            return None;
        }
        Some(Session {
            session_id: sid,
            method: claims
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("browser-session-cookie")
                .to_string(),
            expires_at_ms: exp,
        })
    }

    pub fn issue_ticket(&self, session_id: &str) -> (String, i64) {
        let mut bytes = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut bytes);
        let ticket = URL_SAFE_NO_PAD.encode(bytes);
        let exp = now_ms() + TICKET_TTL_MS;
        let mut tickets = self.tickets.lock().unwrap();
        let now = now_ms();
        tickets.retain(|_, t| t.expires_at_ms > now);
        tickets.insert(
            ticket.clone(),
            Ticket {
                session_id: session_id.to_string(),
                expires_at_ms: exp,
            },
        );
        (ticket, exp)
    }

    /// Accepts tickets issued by this process, and signed websocket tokens
    /// issued by a previous run with the same signing key.
    pub fn check_ticket(&self, ticket: &str) -> bool {
        self.ticket_session_id(ticket).is_some()
    }

    pub fn ticket_session_id(&self, ticket: &str) -> Option<String> {
        if let Some(t) = self.tickets.lock().unwrap().get(ticket) {
            return (t.expires_at_ms > now_ms()).then(|| t.session_id.clone());
        }
        let claims = self.verify_token(ticket)?;
        let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
        if claims.get("kind").and_then(Value::as_str) != Some("websocket") || exp <= now_ms() {
            return None;
        }
        claims.get("sessionId").or_else(|| claims.get("sid")).and_then(Value::as_str).map(str::to_owned)
    }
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
