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
    stop_managed_connector();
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

const TUNNEL_EDGE_HOSTS: &[&str] = &["region1.v2.argotunnel.com", "region2.v2.argotunnel.com"];
const TUNNEL_EDGE_PORT: u16 = 7844;
const PUBLIC_DNS_OVER_HTTPS: &str = "https://1.1.1.1/dns-query";

struct ManagedConnector {
    child: std::process::Child,
    metrics_port: Option<u16>,
    hostname: Option<String>,
}

static MANAGED_CONNECTOR: std::sync::Mutex<Option<ManagedConnector>> = std::sync::Mutex::new(None);

#[derive(Debug, Clone)]
pub struct ConnectorFacts {
    pub ready_connections: u64,
    pub protocol: Option<String>,
}

#[derive(Debug, Clone)]
pub enum EndpointProbe {
    Status {
        status: u16,
        cloudflare_error: Option<String>,
    },
    DnsFailed {
        exists_publicly: Option<bool>,
    },
    Timeout,
    NetworkError,
}

#[derive(Debug, Clone)]
pub struct ReachabilityFacts {
    pub managed_tunnel_configured: bool,
    pub connector: Option<ConnectorFacts>,
    pub endpoint: Option<EndpointProbe>,
    pub edge_reachable: Option<bool>,
}

fn stop_managed_connector() {
    if let Ok(mut guard) = MANAGED_CONNECTOR.lock() {
        if let Some(mut connector) = guard.take() {
            let _ = connector.child.kill();
            let _ = connector.child.wait();
        }
    }
}

fn managed_connector_token(runtime: &Value) -> Option<String> {
    runtime
        .get("connectorToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn start_managed_connector(state: &AppState, runtime: &Value) -> Result<Value, String> {
    let resolved = crate::cloud::resolve(&state.t3_home);
    let binary = resolved
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "cloudflared is not installed on this machine.".to_string())?;
    let token = managed_connector_token(runtime)
        .ok_or_else(|| "The managed tunnel configuration is missing a tunnel token.".to_string())?;
    let hostname = runtime
        .get("hostname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let metrics_port = std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());
    stop_managed_connector();
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("tunnel").arg("--no-autoupdate");
    if let Some(port) = metrics_port {
        cmd.args(["--metrics", &format!("127.0.0.1:{port}")]);
    }
    cmd.arg("run")
        .env("TUNNEL_TOKEN", token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start cloudflared: {e}"))?;
    let pid = child.id();
    let mut guard = MANAGED_CONNECTOR.lock().unwrap();
    *guard = Some(ManagedConnector {
        child,
        metrics_port,
        hostname: hostname.clone(),
    });
    Ok(json!({
        "status": "starting",
        "pid": pid,
        "hostname": hostname,
    }))
}

fn extract_cloudflare_error(body: &str) -> Option<String> {
    let lower = body.to_lowercase();
    for code in ["1033", "1016", "1000", "1001", "1003", "530"] {
        if lower.contains(&format!("error {code}"))
            || lower.contains(&format!("error code: {code}"))
            || lower.contains(&format!("error code {code}"))
        {
            return Some(code.to_owned());
        }
    }
    None
}

fn parse_metrics_ready(ready_status: u16, ready_body: &str, metrics_body: &str) -> ConnectorFacts {
    let ready_connections = serde_json::from_str::<Value>(ready_body)
        .ok()
        .and_then(|v| v.get("readyConnections").and_then(Value::as_u64))
        .unwrap_or_else(|| if ready_status == 200 { 1 } else { 0 });
    let protocol = if metrics_body.contains("protocol=\"quic\"")
        || metrics_body.contains("protocol=quic")
    {
        Some("quic".to_owned())
    } else if metrics_body.contains("protocol=\"http2\"") || metrics_body.contains("protocol=http2")
    {
        Some("http2".to_owned())
    } else {
        None
    };
    ConnectorFacts {
        ready_connections,
        protocol,
    }
}

pub fn classify_reachability(facts: &ReachabilityFacts, checked_at: &str) -> Value {
    let fail = |cause: &str, reason: &str, fix: &str, hint: Option<&str>| {
        json!({
            "status": "unreachable",
            "checkedAt": checked_at,
            "cause": cause,
            "reason": reason,
            "hint": hint,
            "fix": fix,
        })
    };
    let restart = "Restart T3 Code. If it stays, run `t3 connect` again.";

    if !facts.managed_tunnel_configured {
        return fail(
            "not_linked",
            "The server has not set up a T3 Connect tunnel.",
            "Run `t3 connect`, then restart T3 Code so it applies the link.",
            None,
        );
    }
    let Some(connector) = &facts.connector else {
        return fail(
            "connector_not_running",
            "The tunnel client (cloudflared) is not running.",
            "Restart T3 Code. If it stays down, check the server log for relay client errors.",
            None,
        );
    };
    let status = match &facts.endpoint {
        Some(EndpointProbe::Status { status, .. }) => Some(*status),
        _ => None,
    };
    if status == Some(200) {
        return json!({
            "status": "reachable",
            "checkedAt": checked_at,
            "readyConnections": connector.ready_connections,
            "protocol": connector.protocol,
        });
    }
    let is_dns_failed = matches!(facts.endpoint, Some(EndpointProbe::DnsFailed { .. }));
    if facts.edge_reachable == Some(false)
        && status != Some(502)
        && connector.ready_connections == 0
        && !is_dns_failed
    {
        return fail(
            "edge_unreachable",
            &format!("Cloudflare's tunnel port ({TUNNEL_EDGE_PORT}) times out from this machine."),
            &format!(
                "Allow outbound TCP and UDP port {TUNNEL_EDGE_PORT}, or turn off the VPN or firewall that blocks it."
            ),
            Some("A VPN, proxy, or firewall may block it."),
        );
    }
    if status == Some(502) {
        return fail(
            "origin_unreachable",
            "The tunnel is up, but it cannot reach the T3 server on this machine.",
            "Restart T3 Code so the tunnel uses the port the server listens on.",
            None,
        );
    }
    if facts.endpoint.is_none() || connector.ready_connections == 0 {
        return fail(
            "connector_not_ready",
            "cloudflared has not connected to Cloudflare yet.",
            "Wait a minute. If it stays, check the network and the server log.",
            None,
        );
    }
    let cf_error = match &facts.endpoint {
        Some(EndpointProbe::Status {
            cloudflare_error, ..
        }) => cloudflare_error.as_deref(),
        _ => None,
    };
    if status == Some(530) && (cf_error.is_none() || cf_error == Some("1033")) {
        return fail(
            "no_connector",
            "Cloudflare has no live connection from this machine for the tunnel.",
            restart,
            None,
        );
    }
    if status == Some(530) && cf_error == Some("1016") {
        return fail(
            "dns_failed",
            "The T3 Connect address no longer points to this machine's tunnel (Cloudflare error 1016). T3 Connect may have removed this environment.",
            "Link this environment again. Turn T3 Connect off and on in Settings > Sharing & access, or run `t3 connect link` and then restart T3 Code.",
            None,
        );
    }
    if let Some(code) = status {
        let suffix = cf_error
            .map(|c| format!(" (Cloudflare error {c})"))
            .unwrap_or_default();
        return fail(
            "unexpected_response",
            &format!("The T3 Connect address answered with HTTP {code}{suffix}."),
            restart,
            None,
        );
    }
    if let Some(EndpointProbe::DnsFailed { exists_publicly }) = &facts.endpoint {
        return match exists_publicly {
            Some(true) => fail(
                "dns_failed",
                "The T3 Connect address resolves in public DNS, but this network's DNS still has an old cached answer that it does not exist.",
                "Wait. The cached answer usually clears within about 30 minutes.",
                None,
            ),
            Some(false) => fail(
                "dns_failed",
                "The T3 Connect address is missing from public DNS. The relay did not publish it.",
                restart,
                None,
            ),
            None => fail(
                "dns_failed",
                "The T3 Connect address does not resolve from this machine.",
                "Check the DNS settings on this machine or its VPN.",
                None,
            ),
        };
    }
    fail(
        "timeout",
        "The T3 Connect address did not answer from this machine.",
        "Check the network, VPN, or proxy on this machine.",
        None,
    )
}

async fn check_public_dns(client: &reqwest::Client, host: &str) -> Option<bool> {
    let resp = client
        .get(PUBLIC_DNS_OVER_HTTPS)
        .query(&[("name", host), ("type", "A")])
        .header("accept", "application/dns-json")
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    let json: Value = resp.json().await.ok()?;
    let status = json.get("Status").and_then(Value::as_u64)?;
    if status == 0 {
        Some(
            json.get("Answer")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty()),
        )
    } else if status == 3 {
        Some(false)
    } else {
        None
    }
}

async fn probe_edge_reachable() -> bool {
    for host in TUNNEL_EDGE_HOSTS {
        let addr = format!("{host}:{TUNNEL_EDGE_PORT}");
        if tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::TcpStream::connect(&addr),
        )
        .await
        .is_ok_and(|res| res.is_ok())
        {
            return true;
        }
    }
    false
}

async fn probe_connector_facts() -> (Option<ConnectorFacts>, Option<String>) {
    let (metrics_port, hostname) = {
        let mut guard = MANAGED_CONNECTOR.lock().unwrap();
        let Some(connector) = guard.as_mut() else {
            return (None, None);
        };
        if let Ok(Some(_)) = connector.child.try_wait() {
            *guard = None;
            return (None, None);
        }
        (connector.metrics_port, connector.hostname.clone())
    };
    let Some(port) = metrics_port else {
        return (
            Some(ConnectorFacts {
                ready_connections: 0,
                protocol: None,
            }),
            hostname,
        );
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap_or_default();
    let (ready_status, ready_body) = match client
        .get(format!("http://127.0.0.1:{port}/ready"))
        .send()
        .await
    {
        Ok(resp) => {
            let st = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            (st, body)
        }
        Err(_) => (0, String::new()),
    };
    let metrics_body = match client
        .get(format!("http://127.0.0.1:{port}/metrics"))
        .send()
        .await
    {
        Ok(resp) => resp.text().await.unwrap_or_default(),
        Err(_) => String::new(),
    };
    (
        Some(parse_metrics_ready(
            ready_status,
            &ready_body,
            &metrics_body,
        )),
        hostname,
    )
}

pub async fn probe_reachability(state: &AppState) -> Value {
    let checked_at = iso(now_ms());
    let Some(raw_cfg) = read_secret_string(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG) else {
        return classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: false,
                connector: None,
                endpoint: None,
                edge_reachable: None,
            },
            &checked_at,
        );
    };
    let cfg: Value = serde_json::from_str(&raw_cfg).unwrap_or(json!({}));
    let (connector, live_hostname) = probe_connector_facts().await;
    if connector.is_none() {
        return classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: None,
                endpoint: None,
                edge_reachable: None,
            },
            &checked_at,
        );
    }
    let origin =
        read_secret_string(&state.t3_home, CLOUD_ENDPOINT_CONFIRMED_ORIGIN).or_else(|| {
            live_hostname
                .or_else(|| {
                    cfg.get("hostname")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .map(|h| {
                    if h.starts_with("https://") || h.starts_with("http://") {
                        h
                    } else {
                        format!("https://{h}")
                    }
                })
        });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default();
    let endpoint = if let Some(origin) = origin {
        match client
            .get(format!(
                "{}/.well-known/t3/environment",
                origin.trim_end_matches('/')
            ))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let body = if status != 200 {
                    tokio::time::timeout(std::time::Duration::from_secs(2), resp.text())
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                Some(EndpointProbe::Status {
                    status,
                    cloudflare_error: extract_cloudflare_error(&body),
                })
            }
            Err(err) if err.is_timeout() => Some(EndpointProbe::Timeout),
            Err(err) => {
                let msg = err.to_string().to_lowercase();
                if msg.contains("dns")
                    || msg.contains("resolve")
                    || msg.contains("failed to lookup address")
                {
                    let host = url::Url::parse(&origin)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_owned));
                    let exists = match host {
                        Some(h) => check_public_dns(&client, &h).await,
                        None => None,
                    };
                    Some(EndpointProbe::DnsFailed {
                        exists_publicly: exists,
                    })
                } else {
                    Some(EndpointProbe::NetworkError)
                }
            }
        }
    } else {
        None
    };
    let edge_reachable = if matches!(endpoint, Some(EndpointProbe::Status { status: 200, .. })) {
        None
    } else {
        Some(probe_edge_reachable().await)
    };
    classify_reachability(
        &ReachabilityFacts {
            managed_tunnel_configured: true,
            connector,
            endpoint,
            edge_reachable,
        },
        &checked_at,
    )
}

pub fn reachability(state: &AppState) -> Value {
    let checked_at = iso(now_ms());
    if read_secret(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG).is_none() {
        return classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: false,
                connector: None,
                endpoint: None,
                edge_reachable: None,
            },
            &checked_at,
        );
    }
    let (connector, _) = match MANAGED_CONNECTOR.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(c) => match c.child.try_wait() {
                Ok(None) => (
                    Some(ConnectorFacts {
                        ready_connections: 0,
                        protocol: None,
                    }),
                    c.hostname.clone(),
                ),
                _ => {
                    *guard = None;
                    (None, None)
                }
            },
            None => (None, None),
        },
        Err(_) => (None, None),
    };
    classify_reachability(
        &ReachabilityFacts {
            managed_tunnel_configured: true,
            connector,
            endpoint: None,
            edge_reachable: None,
        },
        &checked_at,
    )
}

const CLOUD_CLI_DESIRED_LINK: &str = "cloud-cli-desired-link";

/// The host the relay confirmed for this listener, like TypeScript loopbackUrlHostForAddress.
fn listener_origin_host(host: &str) -> String {
    let host = host.trim();
    if host == "0.0.0.0" || host == "::" || host == "[::]" {
        return "127.0.0.1".to_owned();
    }
    if host.contains(':') && !host.starts_with('[') {
        return format!("[{host}]");
    }
    host.to_owned()
}

fn runtime_configs_match(left: &Value, right: &Value) -> bool {
    ["providerKind", "connectorToken", "tunnelId", "tunnelName"]
        .iter()
        .all(|key| left.get(key) == right.get(key))
}

/// Mirrors TypeScript startManagedTunnelIfOriginConfirmed: the saved managed
/// tunnel restarts only when the relay confirmed this exact config for this listener.
fn confirmed_startup_config(
    desired_link_mode: Option<&str>,
    runtime_config: Option<&str>,
    confirmed_origin: Option<&str>,
    host: &str,
    port: u16,
) -> Option<Value> {
    if desired_link_mode == Some("publish_only") {
        return None;
    }
    let config: Value = serde_json::from_str(runtime_config?).ok()?;
    if config.get("providerKind").and_then(Value::as_str) != Some("cloudflare_tunnel") {
        return None;
    }
    managed_connector_token(&config)?;
    let marker: Value = serde_json::from_str(confirmed_origin?).ok()?;
    let marker_config = marker.get("config")?;
    if !runtime_configs_match(marker_config, &config) {
        return None;
    }
    let origin = marker.get("origin")?;
    if origin.get("localHttpHost").and_then(Value::as_str)
        != Some(listener_origin_host(host).as_str())
        || origin.get("localHttpPort").and_then(Value::as_u64) != Some(u64::from(port))
    {
        return None;
    }
    Some(config)
}

/// Restarts the managed cloudflared connector at server startup when the relay
/// config is already saved and its origin was confirmed for this listener.
pub fn restore_managed_connector_at_startup(state: &AppState, host: &str, port: u16) {
    let desired = read_secret_string(&state.t3_home, CLOUD_CLI_DESIRED_LINK);
    let runtime = read_secret_string(&state.t3_home, CLOUD_ENDPOINT_RUNTIME_CONFIG);
    let marker = read_secret_string(&state.t3_home, CLOUD_ENDPOINT_CONFIRMED_ORIGIN);
    let Some(config) = confirmed_startup_config(
        desired.as_deref(),
        runtime.as_deref(),
        marker.as_deref(),
        host,
        port,
    ) else {
        return;
    };
    if let Err(err) = start_managed_connector(state, &config) {
        eprintln!("[rs3-server] Failed to start the confirmed T3 Connect tunnel: {err}");
    }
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
            let status = start_managed_connector(state, runtime).map_err(|e| (503, e))?;
            // Remember the confirmed origin so startup can restart this connector, like TypeScript.
            let marker = json!({
                "config": runtime,
                "origin": {
                    "localHttpHost": listener_origin_host(&state.bootstrap.host),
                    "localHttpPort": state.bootstrap.port,
                },
            });
            write_secret(
                &state.t3_home,
                CLOUD_ENDPOINT_CONFIRMED_ORIGIN,
                marker.to_string().as_bytes(),
            )
            .map_err(|e| (500, e))?;
            return Ok(json!({ "ok": true, "endpointRuntimeStatus": status }));
        }
    }
    stop_managed_connector();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_reachability_matches_typescript_causes() {
        let now = "2026-12-25T00:00:00.000Z";
        let not_linked = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: false,
                connector: None,
                endpoint: None,
                edge_reachable: None,
            },
            now,
        );
        assert_eq!(not_linked["cause"], "not_linked");

        let no_proc = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: None,
                endpoint: None,
                edge_reachable: None,
            },
            now,
        );
        assert_eq!(no_proc["cause"], "connector_not_running");

        let ok = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: Some(ConnectorFacts {
                    ready_connections: 4,
                    protocol: Some("quic".into()),
                }),
                endpoint: Some(EndpointProbe::Status {
                    status: 200,
                    cloudflare_error: None,
                }),
                edge_reachable: None,
            },
            now,
        );
        assert_eq!(ok["status"], "reachable");
        assert_eq!(ok["readyConnections"], 4);
        assert_eq!(ok["protocol"], "quic");

        let cf_1033 = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: Some(ConnectorFacts {
                    ready_connections: 1,
                    protocol: None,
                }),
                endpoint: Some(EndpointProbe::Status {
                    status: 530,
                    cloudflare_error: Some("1033".into()),
                }),
                edge_reachable: Some(true),
            },
            now,
        );
        assert_eq!(cf_1033["cause"], "no_connector");

        let cf_1016 = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: Some(ConnectorFacts {
                    ready_connections: 1,
                    protocol: None,
                }),
                endpoint: Some(EndpointProbe::Status {
                    status: 530,
                    cloudflare_error: Some("1016".into()),
                }),
                edge_reachable: Some(true),
            },
            now,
        );
        assert_eq!(cf_1016["cause"], "dns_failed");

        let origin_502 = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: Some(ConnectorFacts {
                    ready_connections: 2,
                    protocol: Some("http2".into()),
                }),
                endpoint: Some(EndpointProbe::Status {
                    status: 502,
                    cloudflare_error: None,
                }),
                edge_reachable: Some(false),
            },
            now,
        );
        assert_eq!(origin_502["cause"], "origin_unreachable");

        let edge_down = classify_reachability(
            &ReachabilityFacts {
                managed_tunnel_configured: true,
                connector: Some(ConnectorFacts {
                    ready_connections: 0,
                    protocol: None,
                }),
                endpoint: Some(EndpointProbe::Timeout),
                edge_reachable: Some(false),
            },
            now,
        );
        assert_eq!(edge_down["cause"], "edge_unreachable");
    }

    #[test]
    fn managed_connector_token_comes_from_connector_token() {
        let runtime = json!({ "providerKind": "cloudflare_tunnel", "connectorToken": " abc " });
        assert_eq!(managed_connector_token(&runtime).as_deref(), Some("abc"));
        let legacy = json!({ "tunnelToken": "abc", "token": "abc" });
        assert_eq!(managed_connector_token(&legacy), None);
    }

    #[test]
    fn startup_restarts_only_a_confirmed_managed_tunnel() {
        let config =
            r#"{"providerKind":"cloudflare_tunnel","connectorToken":"tok","tunnelId":"t1"}"#;
        let marker = r#"{"config":{"providerKind":"cloudflare_tunnel","connectorToken":"tok","tunnelId":"t1"},"origin":{"localHttpHost":"127.0.0.1","localHttpPort":3773}}"#;
        let restored = confirmed_startup_config(None, Some(config), Some(marker), "0.0.0.0", 3773);
        assert_eq!(
            restored.and_then(|c| c["connectorToken"].as_str().map(str::to_owned)),
            Some("tok".to_owned())
        );
        // No confirmed origin, another port, a changed token, publish-only, or nothing saved.
        assert!(confirmed_startup_config(None, Some(config), None, "127.0.0.1", 3773).is_none());
        assert!(
            confirmed_startup_config(None, Some(config), Some(marker), "127.0.0.1", 4000).is_none()
        );
        let other =
            r#"{"providerKind":"cloudflare_tunnel","connectorToken":"new","tunnelId":"t1"}"#;
        assert!(
            confirmed_startup_config(None, Some(other), Some(marker), "127.0.0.1", 3773).is_none()
        );
        assert!(confirmed_startup_config(
            Some("publish_only"),
            Some(config),
            Some(marker),
            "127.0.0.1",
            3773
        )
        .is_none());
        assert!(confirmed_startup_config(None, None, Some(marker), "127.0.0.1", 3773).is_none());
    }

    #[test]
    fn parses_cloudflared_metrics_and_error_codes() {
        let facts = parse_metrics_ready(
            200,
            r#"{"status":200,"readyConnections":4}"#,
            r#"cloudflared_tunnel_ha_connections{protocol="quic"} 4"#,
        );
        assert_eq!(facts.ready_connections, 4);
        assert_eq!(facts.protocol.as_deref(), Some("quic"));
        assert_eq!(
            extract_cloudflare_error("Cloudflare Tunnel error 1033").as_deref(),
            Some("1033")
        );
        assert_eq!(
            extract_cloudflare_error("Error code: 1016 origin dns").as_deref(),
            Some("1016")
        );
        assert_eq!(extract_cloudflare_error("ok"), None);
    }
}
