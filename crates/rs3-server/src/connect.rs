use crate::auth::{iso, now_ms};
use crate::state::AppState;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const KEY_PAIR_SECRET: &str = "cloud-link-ed25519-key-pair";
const CLOUD_MINT_PUBLIC_KEY: &str = "cloud-mint-ed25519-public-key";
const CLOUD_ENDPOINT_RUNTIME_CONFIG: &str = "cloud-endpoint-runtime-config";
const CLOUD_ENDPOINT_CONFIRMED_ORIGIN: &str = "cloud-endpoint-confirmed-origin";
const CLOUD_LINKED_USER_ID: &str = "cloud-linked-user-id";
const RELAY_URL_SECRET: &str = "cloud-relay-url";
const RELAY_ISSUER_SECRET: &str = "cloud-relay-issuer";
const RELAY_ENVIRONMENT_CREDENTIAL_SECRET: &str = "cloud-relay-environment-credential";
const PUBLISH_AGENT_ACTIVITY_SECRET: &str = "cloud-publish-agent-activity";
const HOLD_WEBHOOKS_WHILE_OFFLINE_SECRET: &str = "cloud-hold-webhooks-while-offline";
const CLOUD_LINK_REVOKED: &str = "cloud-link-revoked";

const RELAY_LINK_PROOF_TYP: &str = "t3-env-link+jwt";
const RELAY_HEALTH_REQUEST_TYP: &str = "t3-cloud-health+jwt";
const RELAY_HEALTH_RESPONSE_TYP: &str = "t3-env-health+jwt";
const RELAY_MINT_REQUEST_TYP: &str = "t3-cloud-mint+jwt";
const RELAY_MINT_RESPONSE_TYP: &str = "t3-env-mint+jwt";

pub struct ConnectKeys {
    signing: SigningKey,
    public_pem: String,
}

impl ConnectKeys {
    pub fn load(t3_home: &Path) -> Result<Self, String> {
        let dir = secrets_dir(t3_home);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if let Some(raw) = read_secret(t3_home, KEY_PAIR_SECRET) {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&raw) {
                if let (Some(private_pem), Some(public_pem)) = (
                    parsed.get("privateKey").and_then(Value::as_str),
                    parsed.get("publicKey").and_then(Value::as_str),
                ) {
                    if let Ok(signing) = SigningKey::from_pkcs8_pem(&normalize_pem(private_pem)) {
                        return Ok(Self {
                            signing,
                            public_pem: public_pem.to_string(),
                        });
                    }
                }
            }
        }
        let signing = SigningKey::generate(&mut rand::rngs::OsRng);
        let private_pem = signing
            .to_pkcs8_pem(Default::default())
            .map_err(|e| e.to_string())?
            .to_string();
        let public_pem = signing
            .verifying_key()
            .to_public_key_pem(Default::default())
            .map_err(|e| e.to_string())?;
        let encoded = serde_json::to_vec(&json!({
            "privateKey": private_pem,
            "publicKey": public_pem,
        }))
        .map_err(|e| e.to_string())?;
        write_secret(t3_home, KEY_PAIR_SECRET, &encoded)?;
        Ok(Self {
            signing,
            public_pem,
        })
    }

    pub fn sign_jwt(&self, typ: &str, payload: &Value) -> String {
        let header = json!({ "alg": "EdDSA", "typ": typ });
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap_or_default());
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default());
        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = self.signing.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }
}

pub fn secrets_dir(t3_home: &Path) -> PathBuf {
    t3_home.join("secrets")
}

pub fn read_secret(t3_home: &Path, name: &str) -> Option<Vec<u8>> {
    if name.contains(['/', '\\', '\0']) {
        return None;
    }
    std::fs::read(secrets_dir(t3_home).join(format!("{name}.bin"))).ok()
}

pub fn read_secret_string(t3_home: &Path, name: &str) -> Option<String> {
    read_secret(t3_home, name).and_then(|b| String::from_utf8(b).ok())
}

pub fn write_secret(t3_home: &Path, name: &str, value: &[u8]) -> Result<(), String> {
    if name.contains(['/', '\\', '\0']) {
        return Err("invalid secret name".into());
    }
    let dir = secrets_dir(t3_home);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{name}.bin")), value).map_err(|e| e.to_string())
}

pub fn remove_secret(t3_home: &Path, name: &str) {
    let _ = std::fs::remove_file(secrets_dir(t3_home).join(format!("{name}.bin")));
}

pub fn create_secret_once(t3_home: &Path, name: &str, value: &[u8]) -> bool {
    let path = secrets_dir(t3_home).join(format!("{name}.bin"));
    if path.exists() {
        return false;
    }
    std::fs::write(path, value).is_ok()
}

pub fn link_state(state: &AppState) -> Value {
    let cloud_user_id = read_secret_string(&state.t3_home, CLOUD_LINKED_USER_ID);
    let relay_url = read_secret_string(&state.t3_home, RELAY_URL_SECRET);
    let relay_issuer = read_secret_string(&state.t3_home, RELAY_ISSUER_SECRET);
    let endpoint = read_secret(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG);
    let publish = read_secret_string(&state.t3_home, PUBLISH_AGENT_ACTIVITY_SECRET);
    let hold = read_secret_string(&state.t3_home, HOLD_WEBHOOKS_WHILE_OFFLINE_SECRET);
    let revoked = read_secret(&state.t3_home, CLOUD_LINK_REVOKED);
    json!({
        "linked": cloud_user_id.is_some(),
        "linkRevoked": cloud_user_id.is_some() && revoked.is_some(),
        "cloudUserId": cloud_user_id,
        "relayUrl": relay_url,
        "relayIssuer": relay_issuer,
        "managedTunnelActive": endpoint.is_some(),
        "publishAgentActivity": publish.as_deref() == Some("true"),
        "holdWebhooksWhileOffline": hold.as_deref() == Some("true"),
    })
}

pub fn unlink(state: &AppState) -> Value {
    for name in [
        CLOUD_LINKED_USER_ID,
        RELAY_URL_SECRET,
        RELAY_ISSUER_SECRET,
        RELAY_ENVIRONMENT_CREDENTIAL_SECRET,
        CLOUD_MINT_PUBLIC_KEY,
        CLOUD_ENDPOINT_RUNTIME_CONFIG,
        CLOUD_ENDPOINT_CONFIRMED_ORIGIN,
        PUBLISH_AGENT_ACTIVITY_SECRET,
        HOLD_WEBHOOKS_WHILE_OFFLINE_SECRET,
        CLOUD_LINK_REVOKED,
    ] {
        remove_secret(&state.t3_home, name);
    }
    json!({ "ok": true, "endpointRuntimeStatus": { "status": "disabled" } })
}

pub fn update_preferences(state: &AppState, payload: &Value) -> Result<Value, String> {
    let publish = payload
        .get("publishAgentActivity")
        .and_then(Value::as_bool)
        .ok_or_else(|| "publishAgentActivity is required".to_string())?;
    write_secret(
        &state.t3_home,
        PUBLISH_AGENT_ACTIVITY_SECRET,
        if publish { b"true" } else { b"false" },
    )?;
    if let Some(hold) = payload
        .get("holdWebhooksWhileOffline")
        .and_then(Value::as_bool)
    {
        write_secret(
            &state.t3_home,
            HOLD_WEBHOOKS_WHILE_OFFLINE_SECRET,
            if hold { b"true" } else { b"false" },
        )?;
    }
    Ok(link_state(state))
}

pub fn update_live_activity_preference(state: &AppState) -> Value {
    let linked = read_secret(&state.t3_home, CLOUD_LINKED_USER_ID).is_some();
    let revoked = read_secret(&state.t3_home, CLOUD_LINK_REVOKED).is_some();
    let relay = read_secret(&state.t3_home, RELAY_URL_SECRET).is_some();
    json!({ "ok": linked && relay && !revoked })
}

pub fn reachability(state: &AppState) -> Value {
    let checked_at = iso(now_ms());
    if read_secret(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG).is_none() {
        return json!({
            "status": "unreachable",
            "checkedAt": checked_at,
            "cause": "not_linked",
            "reason": "The server has not set up a T3 Connect tunnel.",
            "hint": null,
            "fix": "Run `t3 connect`, then restart T3 Code so it applies the link.",
        });
    }
    json!({
        "status": "unreachable",
        "checkedAt": checked_at,
        "cause": "connector_not_running",
        "reason": "The tunnel client (cloudflared) is not running.",
        "hint": null,
        "fix": "Restart T3 Code. If it stays down, check the server log for relay client errors.",
    })
}

pub fn apply_relay_config(state: &AppState, payload: &Value) -> Result<Value, (u16, String)> {
    let relay_url = payload
        .get("relayUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_secure_relay_url(relay_url) {
        return Err((400, "Invalid relayUrl.".into()));
    }
    if let Some(issuer) = payload.get("relayIssuer").and_then(Value::as_str) {
        if !is_secure_relay_url(issuer) {
            return Err((400, "Invalid relayIssuer.".into()));
        }
    }
    let credential = payload
        .get("environmentCredential")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let cloud_user_id = payload
        .get("cloudUserId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if credential.is_empty() {
        return Err((400, "Invalid environmentCredential.".into()));
    }
    if cloud_user_id.is_empty() {
        return Err((400, "Invalid cloudUserId.".into()));
    }
    let mint_key = payload
        .get("cloudMintPublicKey")
        .and_then(Value::as_str)
        .unwrap_or("");
    if VerifyingKey::from_public_key_pem(&normalize_pem(mint_key)).is_err() {
        return Err((400, "Invalid cloudMintPublicKey.".into()));
    }
    if let Some(existing) = read_secret_string(&state.t3_home, CLOUD_LINKED_USER_ID) {
        if existing != cloud_user_id {
            return Err((
                409,
                "This environment is already linked to another account.".into(),
            ));
        }
    }
    let runtime = payload.get("endpointRuntime");
    if let Some(runtime) = runtime {
        if !runtime.is_null()
            && runtime.get("providerKind").and_then(Value::as_str) != Some("cloudflare_tunnel")
        {
            return Err((503, "The managed tunnel runtime is not available.".into()));
        }
    }
    write_secret(&state.t3_home, RELAY_URL_SECRET, relay_url.as_bytes()).map_err(|e| (500, e))?;
    let issuer = payload
        .get("relayIssuer")
        .and_then(Value::as_str)
        .unwrap_or(relay_url);
    write_secret(&state.t3_home, RELAY_ISSUER_SECRET, issuer.as_bytes()).map_err(|e| (500, e))?;
    write_secret(
        &state.t3_home,
        RELAY_ENVIRONMENT_CREDENTIAL_SECRET,
        credential.as_bytes(),
    )
    .map_err(|e| (500, e))?;
    write_secret(&state.t3_home, CLOUD_MINT_PUBLIC_KEY, mint_key.as_bytes())
        .map_err(|e| (500, e))?;
    remove_secret(&state.t3_home, CLOUD_LINK_REVOKED);
    remove_secret(&state.t3_home, CLOUD_ENDPOINT_CONFIRMED_ORIGIN);
    remove_secret(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG);
    if let Some(runtime) = runtime {
        if !runtime.is_null() {
            write_secret(
                &state.t3_home,
                CLOUD_ENDPOINT_RUNTIME_CONFIG,
                runtime.to_string().as_bytes(),
            )
            .map_err(|e| (500, e))?;
            write_secret(
                &state.t3_home,
                CLOUD_LINKED_USER_ID,
                cloud_user_id.as_bytes(),
            )
            .map_err(|e| (500, e))?;
            return Err((503, "The managed tunnel could not be started.".into()));
        }
    }
    write_secret(
        &state.t3_home,
        CLOUD_LINKED_USER_ID,
        cloud_user_id.as_bytes(),
    )
    .map_err(|e| (500, e))?;
    Ok(json!({ "ok": true, "endpointRuntimeStatus": { "status": "disabled" } }))
}

pub fn link_proof(
    state: &AppState,
    keys: &ConnectKeys,
    payload: &Value,
) -> Result<String, (u16, String)> {
    let endpoint = payload.get("endpoint").cloned().unwrap_or(Value::Null);
    let provider = endpoint
        .get("providerKind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if provider != "cloudflare_tunnel" && provider != "manual" {
        return Err((400, "Invalid endpoint.".into()));
    }
    let challenge = payload
        .get("challenge")
        .and_then(Value::as_str)
        .unwrap_or("");
    let relay_issuer = payload
        .get("relayIssuer")
        .and_then(Value::as_str)
        .unwrap_or("");
    if challenge.is_empty() || relay_issuer.is_empty() {
        return Err((400, "Invalid link proof request.".into()));
    }
    let now_seconds = now_ms() / 1000;
    let issued_at = decode_jwt_unverified(challenge)
        .and_then(|c| c.get("iat").and_then(Value::as_i64))
        .filter(|iat| *iat > 0)
        .unwrap_or(now_seconds);
    let descriptor = state.environment();
    let environment_id = state.environment_id.clone();
    let scopes = if provider == "cloudflare_tunnel" {
        json!(["agent_activity_notifications", "managed_tunnels"])
    } else {
        json!(["agent_activity_notifications"])
    };
    let host = if state.bootstrap.host == "0.0.0.0" || state.bootstrap.host == "::" {
        "127.0.0.1"
    } else {
        state.bootstrap.host.as_str()
    };
    let jwt_payload = json!({
        "iss": format!("t3-env:{environment_id}"),
        "aud": normalize_relay_issuer(relay_issuer),
        "sub": environment_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": issued_at,
        "exp": issued_at + 5 * 60,
        "challenge": challenge,
        "descriptor": descriptor,
        "environmentId": environment_id,
        "environmentPublicKey": keys.public_pem.trim(),
        "endpoint": endpoint,
        "origin": {
            "localHttpHost": host,
            "localHttpPort": state.bootstrap.port,
        },
        "scopes": scopes,
    });
    Ok(keys.sign_jwt(RELAY_LINK_PROOF_TYP, &jwt_payload))
}

pub fn answer_health(
    state: &AppState,
    keys: &ConnectKeys,
    payload: &Value,
) -> Result<Value, (u16, String)> {
    let proof = payload.get("proof").and_then(Value::as_str).unwrap_or("");
    let mint_key = read_secret_string(&state.t3_home, CLOUD_MINT_PUBLIC_KEY)
        .ok_or((500, "Cloud mint public key is missing.".into()))?;
    let relay_issuer = read_secret_string(&state.t3_home, RELAY_ISSUER_SECRET)
        .or_else(|| read_secret_string(&state.t3_home, RELAY_URL_SECRET))
        .ok_or((500, "Cloud relay issuer is missing.".into()))?;
    let environment_id = state.environment_id.clone();
    let linked_user = read_secret_string(&state.t3_home, CLOUD_LINKED_USER_ID)
        .ok_or((500, "Cloud account is missing.".into()))?;
    let claims = verify_relay_jwt(
        &mint_key,
        proof,
        RELAY_HEALTH_REQUEST_TYP,
        &normalize_relay_issuer(&relay_issuer),
        &format!("t3-env:{environment_id}"),
    )
    .ok_or((401, "The health proof was rejected.".into()))?;
    let now_seconds = now_ms() / 1000;
    if claims.get("environmentId").and_then(Value::as_str) != Some(environment_id.as_str())
        || claims.get("sub").and_then(Value::as_str) != Some(linked_user.as_str())
        || !bounded_lifetime(&claims, now_seconds)
        || !exact_scope(&claims, "environment:status")
    {
        return Err((401, "The health proof was rejected.".into()));
    }
    let jti = claims.get("jti").and_then(Value::as_str).unwrap_or("");
    let nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if !consume_replay(&state.t3_home, "cloud-health-jti-", jti)
        || !consume_replay(&state.t3_home, "cloud-health-nonce-", nonce)
    {
        return Err((409, "The health proof was already used.".into()));
    }
    let descriptor = state.environment();
    let checked_at = iso(now_ms());
    let response_payload = json!({
        "iss": format!("t3-env:{environment_id}"),
        "aud": normalize_relay_issuer(&relay_issuer),
        "sub": environment_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": now_seconds,
        "exp": now_seconds + 5 * 60,
        "environmentId": environment_id,
        "requestNonce": nonce,
        "status": "online",
        "descriptor": descriptor,
        "checkedAt": checked_at,
    });
    Ok(json!({
        "environmentId": environment_id,
        "status": "online",
        "descriptor": descriptor,
        "checkedAt": checked_at,
        "proof": keys.sign_jwt(RELAY_HEALTH_RESPONSE_TYP, &response_payload),
    }))
}

pub fn mint_credential(
    state: &AppState,
    _keys: &ConnectKeys,
    payload: &Value,
) -> Result<(Value, String, String), (u16, String)> {
    let proof = payload.get("proof").and_then(Value::as_str).unwrap_or("");
    let mint_key = read_secret_string(&state.t3_home, CLOUD_MINT_PUBLIC_KEY)
        .ok_or((500, "Cloud mint public key is missing.".into()))?;
    let relay_issuer = read_secret_string(&state.t3_home, RELAY_ISSUER_SECRET)
        .or_else(|| read_secret_string(&state.t3_home, RELAY_URL_SECRET))
        .ok_or((500, "Cloud relay issuer is missing.".into()))?;
    let environment_id = state.environment_id.clone();
    let linked_user = read_secret_string(&state.t3_home, CLOUD_LINKED_USER_ID)
        .ok_or((500, "Cloud account is missing.".into()))?;
    let claims = verify_relay_jwt(
        &mint_key,
        proof,
        RELAY_MINT_REQUEST_TYP,
        &normalize_relay_issuer(&relay_issuer),
        &format!("t3-env:{environment_id}"),
    )
    .ok_or((401, "The mint proof was rejected.".into()))?;
    let now_seconds = now_ms() / 1000;
    let thumb = claims
        .get("clientProofKeyThumbprint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cnf = claims
        .get("cnf")
        .and_then(|v| v.get("jkt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if claims.get("environmentId").and_then(Value::as_str) != Some(environment_id.as_str())
        || claims.get("sub").and_then(Value::as_str) != Some(linked_user.as_str())
        || thumb.is_empty()
        || cnf != thumb
        || !bounded_lifetime(&claims, now_seconds)
        || !exact_scope(&claims, "environment:connect")
    {
        return Err((401, "The mint proof was rejected.".into()));
    }
    let jti = claims
        .get("jti")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let nonce = claims
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !consume_replay(&state.t3_home, "cloud-mint-jti-", &jti)
        || !consume_replay(&state.t3_home, "cloud-mint-nonce-", &nonce)
    {
        return Err((409, "The mint proof was already used.".into()));
    }
    Ok((claims, thumb, nonce))
}

pub fn mint_response(
    state: &AppState,
    keys: &ConnectKeys,
    credential: &str,
    expires_at: &str,
    thumbprint: &str,
    nonce: &str,
) -> Result<Value, (u16, String)> {
    let relay_issuer = read_secret_string(&state.t3_home, RELAY_ISSUER_SECRET)
        .or_else(|| read_secret_string(&state.t3_home, RELAY_URL_SECRET))
        .ok_or((500, "Cloud relay issuer is missing.".into()))?;
    let environment_id = state.environment_id.clone();
    let now_seconds = now_ms() / 1000;
    let exp = chrono::DateTime::parse_from_rfc3339(expires_at)
        .map(|d| d.timestamp())
        .unwrap_or(now_seconds + 120);
    let payload = json!({
        "iss": format!("t3-env:{environment_id}"),
        "aud": normalize_relay_issuer(&relay_issuer),
        "sub": environment_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": now_seconds,
        "exp": exp,
        "environmentId": environment_id,
        "clientProofKeyThumbprint": thumbprint,
        "requestNonce": nonce,
        "credential": credential,
    });
    Ok(json!({
        "credential": credential,
        "expiresAt": expires_at,
        "proof": keys.sign_jwt(RELAY_MINT_RESPONSE_TYP, &payload),
    }))
}

fn consume_replay(t3_home: &Path, prefix: &str, value: &str) -> bool {
    let hash = hex::encode(Sha256::digest(value.as_bytes()));
    create_secret_once(
        t3_home,
        &format!("{prefix}{hash}"),
        iso(now_ms()).as_bytes(),
    )
}

fn bounded_lifetime(claims: &Value, now_seconds: i64) -> bool {
    let iat = claims.get("iat").and_then(Value::as_i64).unwrap_or(0);
    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    exp > iat && exp - iat <= 5 * 60 && iat <= now_seconds + 60
}

fn exact_scope(claims: &Value, expected: &str) -> bool {
    claims
        .get("scope")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.len() == 1 && arr[0].as_str() == Some(expected))
}

fn verify_relay_jwt(
    public_pem: &str,
    token: &str,
    typ: &str,
    issuer: &str,
    audience: &str,
) -> Option<Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).ok()?).ok()?;
    if header.get("alg").and_then(Value::as_str) != Some("EdDSA")
        || header.get("typ").and_then(Value::as_str) != Some(typ)
    {
        return None;
    }
    let key = VerifyingKey::from_public_key_pem(&normalize_pem(public_pem)).ok()?;
    let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).ok()?;
    let sig = Signature::from_slice(&sig_bytes).ok()?;
    key.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .ok()?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).ok()?).ok()?;
    if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
        return None;
    }
    if claims.get("aud").and_then(Value::as_str) != Some(audience) {
        return None;
    }
    let now = now_ms() / 1000;
    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    if exp + 60 < now {
        return None;
    }
    Some(claims)
}

fn decode_jwt_unverified(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

fn normalize_pem(value: &str) -> String {
    value.replace("\\n", "\n").trim().to_string()
}

fn normalize_relay_issuer(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

fn is_secure_relay_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().chars().all(|c| c == '/')
}
