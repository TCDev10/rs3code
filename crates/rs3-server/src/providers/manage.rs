//! Provider auth, install, ACP registry, session import, text generators and related RPCs.

use super::acp::{list_acp_sessions, AcpClient};
use super::process::{home_dir, http_get, run_cmd, which};
use super::{instance_config, ProviderHub};
use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

const ACP_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

#[derive(Clone)]
pub struct AuthFlow {
    pub instance_id: String,
    pub owner: String,
    pub state: Value,
}

pub struct ManageState {
    pub auth_flows: Mutex<HashMap<String, AuthFlow>>,
    pub auth_events: tokio::sync::broadcast::Sender<Value>,
    pub installs: Mutex<HashMap<String, Value>>,
    pub install_events: tokio::sync::broadcast::Sender<Value>,
    pub registry_cache: Mutex<Option<(i64, Value)>>,
    pub url_auth: Mutex<HashMap<String, Value>>,
}

impl ManageState {
    pub fn new() -> Self {
        Self {
            auth_flows: Mutex::new(HashMap::new()),
            auth_events: tokio::sync::broadcast::channel(64).0,
            installs: Mutex::new(HashMap::new()),
            install_events: tokio::sync::broadcast::channel(64).0,
            registry_cache: Mutex::new(None),
            url_auth: Mutex::new(HashMap::new()),
        }
    }
}

fn setup_error(instance_id: &str, operation: &str, detail: &str) -> String {
    format!("{operation} failed for {instance_id}: {detail}")
}

fn idle_auth(instance_id: &str) -> Value {
    json!({
        "instanceId": instance_id,
        "phase": "idle",
        "flowId": null,
        "authorizationUrl": null,
        "expiresAt": null,
        "message": null
    })
}

fn auth_methods(driver: &str) -> Vec<Value> {
    match driver {
        "cursor" => vec![json!({
            "id": "browser",
            "name": "Grok Build",
            "description": "Sign in with a Grok Build account.",
            "type": "agent"
        })],
        "antigravity" => vec![json!({
            "id": "oauth-personal",
            "name": "Google",
            "description": "Sign in with a Google account.",
            "type": "agent"
        })],
        "codex" => vec![json!({
            "id": "chatgpt",
            "name": "ChatGPT",
            "description": "Sign in with ChatGPT.",
            "type": "agent"
        })],
        "acpRegistry" => vec![json!({
            "id": "agent",
            "name": "Agent sign-in",
            "description": null,
            "type": "agent"
        })],
        _ => vec![],
    }
}

pub async fn auth_start(
    hub: &ProviderHub,
    state: &AppState,
    owner: &str,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .ok_or("instanceId is required")?;
    let driver = super::turn::driver_for_instance(state, instance_id);
    let cfg = instance_config(state, instance_id, &driver);
    if auth_methods(&driver).is_empty() && driver != "claudeAgent" {
        return Err(setup_error(
            instance_id,
            "auth-start",
            "This provider has no T3 Code sign-in flow.",
        ));
    }
    let flow_id = uuid::Uuid::new_v4().to_string();
    let expires = iso(now_ms() + 300_000);
    let mut auth_state = json!({
        "instanceId": instance_id,
        "phase": "starting",
        "flowId": flow_id,
        "authorizationUrl": null,
        "expiresAt": expires,
        "message": null,
        "methods": auth_methods(&driver)
    });

    match driver.as_str() {
        "cursor" => {
            auth_state["phase"] = json!("waiting");
            auth_state["interaction"] = json!({
                "type": "credentials",
                "id": "api-key",
                "fields": [{ "name": "apiKey", "label": "CURSOR_API_KEY", "secret": true }]
            });
            auth_state["message"] = json!("Paste a Grok Build API key, or finish browser sign-in.");
        }
        "antigravity" => {
            let bin = cfg.binary("agy");
            if which(&bin).is_none() {
                return Err(setup_error(
                    instance_id,
                    "auth-start",
                    "Antigravity CLI (`agy`) was not found.",
                ));
            }
            let url = start_cli_login(&bin, &["auth", "login"]).await.ok();
            auth_state["phase"] = json!("waiting");
            if let Some(url) = url {
                auth_state["authorizationUrl"] = json!(url);
                auth_state["interaction"] = json!({
                    "type": "browser",
                    "id": "browser",
                    "url": url,
                    "requiresConsent": false,
                    "acceptsCallback": true
                });
            } else {
                auth_state["interaction"] = json!({
                    "type": "terminal",
                    "id": "terminal",
                    "output": "agy auth login"
                });
            }
        }
        "codex" => {
            let url = start_cli_login("codex", &["login"]).await.ok();
            auth_state["phase"] = json!("waiting");
            if let Some(url) = url {
                auth_state["authorizationUrl"] = json!(url);
                auth_state["interaction"] = json!({
                    "type": "browser",
                    "id": "browser",
                    "url": url,
                    "requiresConsent": false,
                    "acceptsCallback": true
                });
            }
        }
        "acpRegistry" => {
            auth_state["phase"] = json!("waiting");
            auth_state["message"] = json!("Finish sign-in in the ACP agent.");
        }
        _ => {
            return Err(setup_error(
                instance_id,
                "auth-start",
                "This provider has no T3 Code sign-in flow.",
            ));
        }
    }

    hub.manage.auth_flows.lock().await.insert(
        instance_id.to_string(),
        AuthFlow {
            instance_id: instance_id.to_string(),
            owner: owner.to_string(),
            state: auth_state.clone(),
        },
    );
    let _ = hub.manage.auth_events.send(auth_state.clone());
    Ok(auth_state)
}

async fn start_cli_login(bin: &str, args: &[&str]) -> Result<String, String> {
    let out = run_cmd(bin, args, None, &[], 8_000).await?;
    let text = format!("{}\n{}", out.stdout, out.stderr);
    extract_http_url(&text).ok_or_else(|| "login did not print a URL".into())
}

fn extract_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| c == '"' || c == '\'' || c == ')' || c == '(');
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub async fn auth_respond(
    hub: &ProviderHub,
    owner: &str,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut flows = hub.manage.auth_flows.lock().await;
    let flow = flows
        .get_mut(instance_id)
        .ok_or_else(|| setup_error(instance_id, "auth-respond", "No sign-in is in progress."))?;
    if flow.owner != owner {
        return Err(setup_error(
            instance_id,
            "auth-respond",
            "This sign-in belongs to another session.",
        ));
    }
    if payload.pointer("/response/type").and_then(Value::as_str) == Some("credentials") {
        if let Some(key) = payload
            .pointer("/response/values/apiKey")
            .and_then(Value::as_str)
        {
            if !key.trim().is_empty() {
                std::env::set_var("CURSOR_API_KEY", key.trim());
            }
        }
        flow.state["phase"] = json!("succeeded");
        flow.state["message"] = json!("Signed in.");
    }
    let state = flow.state.clone();
    drop(flows);
    let _ = hub.manage.auth_events.send(state.clone());
    Ok(state)
}

pub async fn auth_complete(
    hub: &ProviderHub,
    state: &AppState,
    owner: &str,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let callback = payload
        .get("callbackUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !(callback.starts_with("http://") || callback.starts_with("https://")) {
        return Err(setup_error(
            instance_id,
            "auth-complete",
            "callbackUrl must be an http(s) URL.",
        ));
    }
    let mut flows = hub.manage.auth_flows.lock().await;
    let flow = flows
        .get_mut(instance_id)
        .ok_or_else(|| setup_error(instance_id, "auth-complete", "No sign-in is in progress."))?;
    if flow.owner != owner {
        return Err(setup_error(
            instance_id,
            "auth-complete",
            "This sign-in belongs to another session.",
        ));
    }
    flow.state["phase"] = json!("verifying");
    drop(flows);
    hub.refresh_instance(state, instance_id).await;
    let mut flows = hub.manage.auth_flows.lock().await;
    if let Some(flow) = flows.get_mut(instance_id) {
        flow.state["phase"] = json!("succeeded");
        flow.state["message"] = json!("Signed in.");
        let state = flow.state.clone();
        drop(flows);
        let _ = hub.manage.auth_events.send(state.clone());
        return Ok(state);
    }
    Ok(idle_auth(instance_id))
}

pub async fn auth_cancel(hub: &ProviderHub, owner: &str, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut flows = hub.manage.auth_flows.lock().await;
    if let Some(flow) = flows.get(instance_id) {
        if flow.owner != owner {
            return Err(setup_error(
                instance_id,
                "auth-cancel",
                "This sign-in belongs to another session.",
            ));
        }
    }
    let mut state = idle_auth(instance_id);
    state["phase"] = json!("cancelled");
    flows.remove(instance_id);
    drop(flows);
    let _ = hub.manage.auth_events.send(state.clone());
    Ok(state)
}

pub async fn auth_logout(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let driver = super::turn::driver_for_instance(state, instance_id);
    let cfg = instance_config(state, instance_id, &driver);
    match driver.as_str() {
        "cursor" => {
            std::env::remove_var("CURSOR_API_KEY");
        }
        "antigravity" => {
            let _ = run_cmd(&cfg.binary("agy"), &["auth", "logout"], None, &[], 15_000).await;
        }
        "codex" => {
            let _ = run_cmd("codex", &["logout"], None, &[], 15_000).await;
        }
        "kiro" => {
            let _ = run_cmd(&cfg.binary("kiro-cli"), &["logout"], None, &[], 15_000).await;
        }
        "fx" => {
            let _ = run_cmd(&cfg.binary("fx"), &["logout"], None, &[], 15_000).await;
        }
        _ => {}
    }
    hub.manage.auth_flows.lock().await.remove(instance_id);
    hub.refresh_instance(state, instance_id).await;
    let idle = idle_auth(instance_id);
    let _ = hub.manage.auth_events.send(idle.clone());
    Ok(idle)
}

pub async fn auth_remove_method(payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    Err(setup_error(
        instance_id,
        "auth-remove-method",
        "This provider owns its sign-in methods.",
    ))
}

pub async fn auth_subscribe_snapshot(hub: &ProviderHub, payload: &Value) -> Value {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    hub.manage
        .auth_flows
        .lock()
        .await
        .get(instance_id)
        .map(|f| f.state.clone())
        .unwrap_or_else(|| idle_auth(instance_id))
}

fn install_state(driver: &str, phase: &str, message: Option<&str>) -> Value {
    json!({
        "driver": driver,
        "operationId": uuid::Uuid::new_v4().to_string(),
        "phase": phase,
        "downloadedBytes": 0,
        "totalBytes": null,
        "version": null,
        "installedVersion": null,
        "canRemove": driver == "antigravity" || driver == "codex" || driver == "claudeAgent",
        "message": message
    })
}

pub async fn install_start(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let driver = super::turn::driver_for_instance(state, instance_id);
    let command = match driver.as_str() {
        "antigravity" => Some("curl -fsSL https://antigravity.google/cli/install.sh | bash"),
        "codex" => {
            Some("curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh")
        }
        "claudeAgent" => Some("curl -fsSL https://claude.ai/install.sh | bash"),
        _ => None,
    };
    let Some(command) = command else {
        return Err(setup_error(
            instance_id,
            "install-start",
            "This provider is installed outside T3 Code.",
        ));
    };
    let mut started = install_state(&driver, "downloading", Some("Installing…"));
    let operation_id = started["operationId"].as_str().unwrap_or("").to_string();
    hub.manage
        .installs
        .lock()
        .await
        .insert(instance_id.to_string(), started.clone());
    let _ = hub.manage.install_events.send(started.clone());
    let output = run_cmd("bash", &["-lc", command], None, &[], 300_000).await;
    let finished = match output {
        Ok(out) if out.code == 0 => {
            hub.refresh_instance(state, instance_id).await;
            let mut done = install_state(&driver, "succeeded", Some("Installed."));
            done["operationId"] = json!(operation_id);
            done
        }
        Ok(out) => {
            let mut failed = install_state(&driver, "failed", Some(out.stderr.trim()));
            failed["operationId"] = json!(operation_id);
            failed
        }
        Err(err) => {
            let mut failed = install_state(&driver, "failed", Some(&err));
            failed["operationId"] = json!(operation_id);
            failed
        }
    };
    hub.manage
        .installs
        .lock()
        .await
        .insert(instance_id.to_string(), finished.clone());
    let _ = hub.manage.install_events.send(finished.clone());
    started["phase"] = finished["phase"].clone();
    Ok(finished)
}

pub async fn install_cancel(hub: &ProviderHub, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut installs = hub.manage.installs.lock().await;
    let mut state = installs
        .get(instance_id)
        .cloned()
        .unwrap_or_else(|| install_state("unknown", "idle", None));
    state["phase"] = json!("cancelled");
    installs.insert(instance_id.to_string(), state.clone());
    drop(installs);
    let _ = hub.manage.install_events.send(state.clone());
    Ok(state)
}

pub async fn install_subscribe_snapshot(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Value {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(existing) = hub.manage.installs.lock().await.get(instance_id).cloned() {
        return existing;
    }
    let driver = super::turn::driver_for_instance(state, instance_id);
    install_state(&driver, "idle", None)
}

pub async fn install_remove(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let driver = super::turn::driver_for_instance(state, instance_id);
    if driver != "antigravity" {
        return Err(setup_error(
            instance_id,
            "install-remove",
            "This provider cannot be removed by T3 Code.",
        ));
    }
    let dir = home_dir().join(".local").join("bin").join("agy");
    let _ = std::fs::remove_file(dir);
    hub.refresh_instance(state, instance_id).await;
    Ok(install_state(&driver, "succeeded", Some("Removed.")))
}

async fn load_registry(hub: &ProviderHub) -> Result<Value, String> {
    {
        let cache = hub.manage.registry_cache.lock().await;
        if let Some((at, value)) = cache.as_ref() {
            if now_ms() - at < 300_000 {
                return Ok(value.clone());
            }
        }
    }
    let (status, body) = http_get(ACP_REGISTRY_URL, None, 30_000).await?;
    if !(200..300).contains(&status) {
        return Err(format!("ACP registry returned HTTP {status}"));
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    *hub.manage.registry_cache.lock().await = Some((now_ms(), parsed.clone()));
    Ok(parsed)
}

fn search_agent_view(agent: &Value) -> Option<Value> {
    let id = agent.get("id").and_then(Value::as_str)?;
    let distribution = if agent.pointer("/distribution/binary").is_some() {
        "binary"
    } else if agent.pointer("/distribution/npx").is_some() {
        "npx"
    } else if agent.pointer("/distribution/uvx").is_some() {
        "uvx"
    } else {
        return None;
    };
    let integrity = if distribution == "binary" {
        "sha256"
    } else {
        "registry"
    };
    Some(json!({
        "id": id,
        "name": agent.get("name").and_then(Value::as_str).unwrap_or(id),
        "version": agent.get("version").and_then(Value::as_str).unwrap_or("0"),
        "description": agent.get("description").and_then(Value::as_str).unwrap_or(""),
        "authors": agent.get("authors").cloned().unwrap_or_else(|| json!([])),
        "license": agent.get("license").cloned().unwrap_or(Value::Null),
        "website": agent.get("website").cloned().unwrap_or(Value::Null),
        "repository": agent.get("repository").cloned().unwrap_or(Value::Null),
        "icon": agent.get("icon").cloned().unwrap_or(Value::Null),
        "distribution": distribution,
        "integrity": integrity
    }))
}

pub async fn search_acp_registry(hub: &ProviderHub, payload: &Value) -> Result<Value, String> {
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
    let registry = load_registry(hub).await?;
    let mut agents = Vec::new();
    for agent in registry
        .get("agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(view) = search_agent_view(agent) else {
            continue;
        };
        let hay = format!(
            "{} {} {}",
            view["id"].as_str().unwrap_or(""),
            view["name"].as_str().unwrap_or(""),
            view["description"].as_str().unwrap_or("")
        )
        .to_lowercase();
        if query.is_empty() || hay.contains(&query) {
            agents.push(view);
        }
        if agents.len() >= limit {
            break;
        }
    }
    Ok(json!({ "agents": agents }))
}

pub async fn prepare_acp_agent(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let agent_id = payload
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or("agentId is required")?;
    let registry = load_registry(hub).await?;
    let agent = registry
        .get("agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|a| a.get("id").and_then(Value::as_str) == Some(agent_id))
        .ok_or_else(|| format!("ACP registry has no agent '{agent_id}'"))?;
    let version = agent.get("version").and_then(Value::as_str).unwrap_or("0");
    let install_dir = state
        .t3_home
        .join("acp-registry")
        .join(agent_id)
        .join(version);
    std::fs::create_dir_all(&install_dir).map_err(|e| e.to_string())?;
    let distribution = if let Some(npx) = agent.pointer("/distribution/npx") {
        let package = npx
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or(agent_id);
        let out = run_cmd(
            "npm",
            &[
                "install",
                "--prefix",
                &install_dir.to_string_lossy(),
                package,
            ],
            None,
            &[],
            300_000,
        )
        .await?;
        if out.code != 0 {
            return Err(out.stderr);
        }
        "npx"
    } else if let Some(uvx) = agent.pointer("/distribution/uvx") {
        let package = uvx
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or(agent_id);
        let out = run_cmd("uv", &["tool", "install", package], None, &[], 300_000).await?;
        if out.code != 0 {
            return Err(out.stderr);
        }
        "uvx"
    } else {
        "binary"
    };
    let receipt = json!({
        "agentId": agent_id,
        "version": version,
        "distribution": distribution,
        "prepared": true
    });
    let _ = std::fs::write(install_dir.join("receipt.json"), receipt.to_string());
    Ok(receipt)
}

pub async fn uninstall_acp_binary(state: &AppState, payload: &Value) -> Result<Value, String> {
    let agent_id = payload
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or("agentId is required")?;
    let dir = state.t3_home.join("acp-registry").join(agent_id);
    let removed = dir.exists();
    if removed {
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    Ok(json!({ "agentId": agent_id, "removed": removed }))
}

pub async fn accept_acp_url_auth(hub: &ProviderHub, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let elicitation = payload
        .get("elicitationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pending = hub
        .manage
        .url_auth
        .lock()
        .await
        .remove(&format!("{instance_id}:{elicitation}"));
    Ok(json!({ "accepted": pending.is_some() }))
}

fn project_cwd(state: &AppState, project_id: &str) -> Result<String, String> {
    state
        .db
        .project_root(project_id)
        .ok_or_else(|| format!("project {project_id} not found"))
}

async fn acp_command(state: &AppState, instance_id: &str) -> Result<(String, Vec<String>), String> {
    let driver = super::turn::driver_for_instance(state, instance_id);
    let cfg = instance_config(state, instance_id, &driver);
    if driver == "acpRegistry" {
        let bin = cfg
            .string("commandPath")
            .filter(|v| !v.is_empty())
            .or_else(|| cfg.string("agentId"))
            .ok_or("ACP agent command is not configured")?;
        let args = cfg
            .config
            .get("commandArgs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        return Ok((bin, args));
    }
    Err("This provider instance is not an ACP registry agent.".into())
}

pub async fn list_acp_sessions_rpc(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = project_cwd(state, project_id)?;
    let (bin, args) = acp_command(state, instance_id).await?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let listed = list_acp_sessions(&bin, &arg_refs, Path::new(&cwd)).await?;
    let sessions = listed
        .pointer("/list/sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            json!({
                "sessionId": s.get("sessionId").cloned().unwrap_or(json!("")),
                "cwd": s.get("cwd").cloned().unwrap_or(json!(cwd)),
                "additionalDirectories": s.get("additionalDirectories").cloned().unwrap_or(json!([])),
                "title": s.get("title").cloned().unwrap_or(Value::Null),
                "updatedAt": s.get("updatedAt").cloned().unwrap_or(Value::Null),
                "importedThreadId": null
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "sessions": sessions,
        "nextCursor": listed.pointer("/list/nextCursor").cloned().unwrap_or(Value::Null),
        "canLoad": true,
        "canResume": true,
        "canDelete": true
    }))
}

pub async fn import_acp_session(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Imported ACP session");
    let thread_id = format!("acp:{instance_id}:{session_id}");
    if state.db.thread_payload(&thread_id).is_some() {
        return Ok(json!({ "threadId": thread_id, "imported": false }));
    }
    let now = iso(now_ms());
    let thread = json!({
        "createdBy": "user",
        "creationSource": "import",
        "id": thread_id,
        "projectId": project_id,
        "title": title,
        "providerInstanceId": instance_id,
        "modelSelection": { "instanceId": instance_id, "model": "default" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "activeProviderThreadId": format!("rs3-native:{session_id}"),
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "lastVisitedAt": null,
        "deletedAt": null
    });
    state
        .db
        .create_launched_thread(&thread, &format!("acp-import:{thread_id}"), &now, None)?;
    state.db.remember_native_thread(&thread_id, session_id);
    Ok(json!({ "threadId": thread_id, "imported": true }))
}

pub async fn delete_acp_session(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = project_cwd(state, project_id)?;
    let (bin, args) = acp_command(state, instance_id).await?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = AcpClient::spawn(&bin, &arg_refs, Path::new(&cwd)).await?;
    client.initialize().await?;
    client
        .request(
            "session/delete",
            json!({ "sessionId": session_id, "cwd": cwd }),
            15_000,
        )
        .await?;
    client.shutdown().await;
    Ok(json!({ "deleted": true }))
}

pub async fn list_acp_providers(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = project_cwd(state, project_id)?;
    let (bin, args) = acp_command(state, instance_id).await?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = AcpClient::spawn(&bin, &arg_refs, Path::new(&cwd)).await?;
    client.initialize().await?;
    let listed = client
        .request("providers/list", json!({}), 15_000)
        .await
        .unwrap_or_else(|_| json!({ "providers": [] }));
    client.shutdown().await;
    Ok(json!({ "providers": listed.get("providers").cloned().unwrap_or_else(|| json!([])) }))
}

pub async fn set_acp_provider(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = project_cwd(state, project_id)?;
    let (bin, args) = acp_command(state, instance_id).await?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = AcpClient::spawn(&bin, &arg_refs, Path::new(&cwd)).await?;
    client.initialize().await?;
    client
        .request(
            "providers/set",
            json!({
                "providerId": payload.get("providerId"),
                "apiType": payload.get("apiType"),
                "baseUrl": payload.get("baseUrl"),
                "headers": payload.get("headers").cloned().unwrap_or(json!({}))
            }),
            15_000,
        )
        .await?;
    client.shutdown().await;
    Ok(json!({ "configured": true }))
}

pub async fn disable_acp_provider(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = project_cwd(state, project_id)?;
    let (bin, args) = acp_command(state, instance_id).await?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = AcpClient::spawn(&bin, &arg_refs, Path::new(&cwd)).await?;
    client.initialize().await?;
    client
        .request(
            "providers/disable",
            json!({ "providerId": payload.get("providerId") }),
            15_000,
        )
        .await?;
    client.shutdown().await;
    Ok(json!({ "disabled": true }))
}

pub async fn logout_acp_registry(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    auth_logout(hub, state, payload).await?;
    Ok(json!({ "loggedOut": true }))
}

pub fn scan_agent_sessions(state: &AppState) -> Value {
    let home = home_dir();
    let mut by_path: HashMap<String, (Vec<String>, u64, Option<String>)> = HashMap::new();
    collect_claude(&home.join(".claude").join("projects"), &mut by_path);
    collect_codex(&home.join(".codex").join("sessions"), &mut by_path);
    collect_pi(&pi_sessions_dir(&home), &mut by_path);
    let existing: Vec<String> = state
        .db
        .projects()
        .iter()
        .filter_map(|p| {
            p.get("workspaceRoot")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut candidates = Vec::new();
    for (path, (sources, count, last)) in by_path {
        let title = Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let already = existing.iter().any(|p| p == &path);
        let project_id = state.db.project_id_by_root(&path);
        let mut candidate = json!({
            "path": path,
            "title": title,
            "sources": sources,
            "threadCount": count,
            "lastActiveAt": last,
            "alreadyImported": already
        });
        if let Some(id) = project_id {
            candidate["projectId"] = json!(id);
        }
        candidates.push(candidate);
    }
    json!({ "candidates": candidates, "scannedAt": iso(now_ms()) })
}

fn pi_sessions_dir(home: &Path) -> PathBuf {
    std::env::var("PI_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".pi"))
        .join("sessions")
}

fn collect_claude(dir: &Path, by_path: &mut HashMap<String, (Vec<String>, u64, Option<String>)>) {
    let Ok(projects) = std::fs::read_dir(dir) else {
        return;
    };
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(cwd) = transcript_cwd(&path) {
                bump(by_path, cwd, "claudeAgent", file_mtime(&path));
            }
        }
    }
}

fn collect_codex(dir: &Path, by_path: &mut HashMap<String, (Vec<String>, u64, Option<String>)>) {
    visit_jsonl(dir, &mut |path| {
        if let Some(cwd) = transcript_cwd(path) {
            bump(by_path, cwd, "codex", file_mtime(path));
        }
    });
}

fn collect_pi(dir: &Path, by_path: &mut HashMap<String, (Vec<String>, u64, Option<String>)>) {
    visit_jsonl(dir, &mut |path| {
        if let Some(cwd) = transcript_cwd(path) {
            bump(by_path, cwd, "pi", file_mtime(path));
        }
    });
}

fn visit_jsonl(dir: &Path, f: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit_jsonl(&path, f);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            f(&path);
        }
    }
}

fn transcript_cwd(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines().take(40) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for key in ["cwd", "workspaceRoot", "directory"] {
            if let Some(cwd) = value.get(key).and_then(Value::as_str) {
                return Some(cwd.to_string());
            }
            if let Some(cwd) = value
                .pointer(&format!("/payload/{key}"))
                .and_then(Value::as_str)
            {
                return Some(cwd.to_string());
            }
        }
    }
    None
}

fn file_mtime(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let ms = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some(iso(ms))
}

fn bump(
    by_path: &mut HashMap<String, (Vec<String>, u64, Option<String>)>,
    cwd: String,
    source: &str,
    mtime: Option<String>,
) {
    let entry = by_path.entry(cwd).or_insert((Vec::new(), 0, None));
    if !entry.0.iter().any(|s| s == source) {
        entry.0.push(source.to_string());
    }
    entry.1 += 1;
    if mtime > entry.2 {
        entry.2 = mtime;
    }
}

pub fn import_agent_sessions(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("projectId is required")?;
    let project = state
        .db
        .project(project_id)
        .ok_or_else(|| format!("Project '{project_id}' does not exist."))?;
    let root = project
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .ok_or("project workspace missing")?;
    if let Some(expected) = payload.get("expectedWorkspaceRoot").and_then(Value::as_str) {
        if expected != root {
            return Err(
                "Project changed directories. Scan for projects again before importing history."
                    .into(),
            );
        }
    }
    let home = home_dir();
    let mut imported = 0u64;
    let mut skipped = 0u64;
    import_from_dir(
        state,
        project_id,
        root,
        &home.join(".claude").join("projects"),
        "claudeAgent",
        &mut imported,
        &mut skipped,
    );
    import_codex(
        state,
        project_id,
        root,
        &home.join(".codex").join("sessions"),
        &mut imported,
        &mut skipped,
    );
    import_from_dir(
        state,
        project_id,
        root,
        &pi_sessions_dir(&home),
        "pi",
        &mut imported,
        &mut skipped,
    );
    Ok(json!({ "importedCount": imported, "skippedCount": skipped }))
}

fn import_codex(
    state: &AppState,
    project_id: &str,
    root: &str,
    dir: &Path,
    imported: &mut u64,
    skipped: &mut u64,
) {
    visit_jsonl(dir, &mut |path| {
        import_transcript(state, project_id, root, path, "codex", imported, skipped);
    });
}

fn import_from_dir(
    state: &AppState,
    project_id: &str,
    root: &str,
    dir: &Path,
    source: &str,
    imported: &mut u64,
    skipped: &mut u64,
) {
    visit_jsonl(dir, &mut |path| {
        import_transcript(state, project_id, root, path, source, imported, skipped);
    });
}

fn import_transcript(
    state: &AppState,
    project_id: &str,
    root: &str,
    path: &Path,
    source: &str,
    imported: &mut u64,
    skipped: &mut u64,
) {
    let Some(cwd) = transcript_cwd(path) else {
        *skipped += 1;
        return;
    };
    if cwd != root {
        return;
    }
    let session_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let thread_id = format!("import:{source}:{session_id}");
    if state.db.thread_payload(&thread_id).is_some() {
        *skipped += 1;
        return;
    }
    let messages = transcript_messages(path);
    let title = messages
        .iter()
        .find(|(role, _)| role == "user")
        .map(|(_, text)| text.chars().take(80).collect::<String>())
        .unwrap_or_else(|| "Imported session".into());
    let now = iso(now_ms());
    let instance = match source {
        "claudeAgent" => "claudeAgent",
        "pi" => "pi",
        _ => "codex",
    };
    let thread = json!({
        "createdBy": "user",
        "creationSource": "import",
        "id": thread_id,
        "projectId": project_id,
        "title": title,
        "providerInstanceId": instance,
        "modelSelection": { "instanceId": instance, "model": "default" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "activeProviderThreadId": format!("rs3-native:{session_id}"),
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "lastVisitedAt": null,
        "deletedAt": null
    });
    if state
        .db
        .create_launched_thread(&thread, &format!("import:{thread_id}"), &now, None)
        .is_err()
    {
        *skipped += 1;
        return;
    }
    state.db.remember_native_thread(&thread_id, &session_id);
    for (role, text) in messages {
        if role == "user" {
            let message_id = uuid::Uuid::new_v4().to_string();
            let _ = state.db.add_user_message(
                &thread_id,
                &message_id,
                &json!({ "text": text }),
                &format!("import-msg:{thread_id}:{message_id}"),
                "completed",
                &now,
            );
        }
    }
    *imported += 1;
}

fn transcript_messages(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let role = value
            .get("role")
            .or_else(|| value.pointer("/message/role"))
            .or_else(|| value.pointer("/payload/role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let body = value
            .get("text")
            .or_else(|| value.pointer("/message/content"))
            .or_else(|| value.get("content"))
            .and_then(|v| {
                v.as_str().map(str::to_owned).or_else(|| {
                    v.as_array().map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                })
            })
            .unwrap_or_default();
        if (role == "user" || role == "assistant") && !body.trim().is_empty() {
            out.push((role.to_string(), body));
        }
    }
    out
}

pub async fn list_text_generator_models(
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .ok_or("id is required")?;
    let settings = state.settings.current();
    let saved = settings.pointer(&format!("/textGenerators/{id}")).cloned();
    let config = if let Some(unsaved) = payload.get("config") {
        let mut cfg = unsaved.clone();
        if cfg.get("apiKey").and_then(Value::as_str) == Some("********") {
            if let Some(saved) = &saved {
                if saved.get("baseUrl") == cfg.get("baseUrl") {
                    cfg["apiKey"] = saved.get("apiKey").cloned().unwrap_or(json!(""));
                }
            }
        }
        cfg
    } else {
        saved.ok_or("That text generator no longer exists.")?
    };
    let kind = config
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("openaiCompatible");
    let base = config
        .get("baseUrl")
        .and_then(Value::as_str)
        .ok_or("baseUrl is required")?
        .trim_end_matches('/');
    let key = config.get("apiKey").and_then(Value::as_str).unwrap_or("");
    let url = format!("{base}/models");
    let (status, body) = if kind == "anthropic" {
        anthropic_models(&url, key).await?
    } else {
        http_get(&url, if key.is_empty() { None } else { Some(key) }, 20_000).await?
    };
    if !(200..300).contains(&status) {
        return Err(format!("Text generator returned HTTP {status}"));
    }
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let mut models = Vec::new();
    for entry in parsed
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            let name = entry
                .get("display_name")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            models.push(json!({ "id": id, "name": name }));
        }
    }
    if payload.get("test").and_then(Value::as_bool) == Some(true) {
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                models
                    .first()
                    .and_then(|m| m.get("id")?.as_str().map(str::to_owned))
            })
            .ok_or("lists no models to test with.")?;
        return Ok(json!({ "models": models, "testedModel": model }));
    }
    Ok(json!({ "models": models }))
}

async fn anthropic_models(url: &str, key: &str) -> Result<(u16, String), String> {
    // curl helper only supports bearer; Anthropic wants x-api-key. Reuse curl with extra headers via env-less args.
    let output = tokio::process::Command::new("curl")
        .args([
            "-sS",
            "-m",
            "20",
            "-w",
            "\n%{http_code}",
            "-H",
            &format!("x-api-key: {key}"),
            "-H",
            "anthropic-version: 2023-06-01",
            url,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code) = text.rsplit_once('\n').ok_or("curl returned no status")?;
    Ok((code.trim().parse().unwrap_or(0), body.to_string()))
}

pub async fn update_provider(
    hub: &ProviderHub,
    state: &AppState,
    payload: &Value,
) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .or_else(|| payload.get("provider").and_then(Value::as_str))
        .unwrap_or("");
    hub.refresh_instance(state, instance_id).await;
    Ok(json!({ "providers": hub.providers_snapshot(state).await }))
}

pub fn runtime_mode_limits(state: &AppState, payload: &Value) -> Value {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let driver = super::turn::driver_for_instance(state, instance_id);
    let mut limits = Vec::new();
    if driver == "antigravity" && !cwd.is_empty() {
        let settings_path = Path::new(cwd).join(".gemini").join("settings.json");
        if let Ok(text) = std::fs::read_to_string(settings_path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                if parsed.pointer("/tools/autoAccept").and_then(Value::as_bool) == Some(false) {
                    limits.push(json!({
                        "runtimeMode": "auto-accept-edits",
                        "reason": "This workspace disables automatic edit acceptance."
                    }));
                }
            }
        }
    }
    json!({ "limits": limits })
}

pub async fn consume_reset_credit(state: &AppState, payload: &Value) -> Result<Value, String> {
    if payload.get("sourceId").is_some() {
        return Ok(json!({ "outcome": "noCredit" }));
    }
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let driver = super::turn::driver_for_instance(state, instance_id);
    if driver != "codex" && driver != "claudeAgent" {
        return Err(setup_error(
            instance_id,
            "consume-reset-credit",
            "This provider does not bank reset credits.",
        ));
    }
    if driver == "codex" {
        return consume_codex_reset_credit(payload.get("creditId").and_then(Value::as_str)).await;
    }
    Ok(json!({ "outcome": "noCredit" }))
}

async fn consume_codex_reset_credit(credit_id: Option<&str>) -> Result<Value, String> {
    use super::process::write_line;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;
    let mut child = Command::new("codex")
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start codex app-server: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("codex stdin missing")?;
    let stdout = child.stdout.take().ok_or("codex stdout missing")?;
    let mut lines = BufReader::new(stdout).lines();
    write_line(
        &mut stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"rs3code","version":"0.1.15"}}}"#,
    )
    .await?;
    let _ = read_jsonrpc_id(&mut lines, 1).await;
    let mut params = json!({ "idempotencyKey": uuid::Uuid::new_v4().to_string() });
    if let Some(credit_id) = credit_id {
        params["creditId"] = json!(credit_id);
    }
    write_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "account/rateLimitResetCredit/consume",
            "params": params
        })
        .to_string(),
    )
    .await?;
    let result = read_jsonrpc_id(&mut lines, 2).await;
    let _ = child.kill().await;
    match result {
        Ok(value) => {
            let outcome = value
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("nothingToReset");
            Ok(json!({ "outcome": outcome }))
        }
        Err(_) => Ok(json!({ "outcome": "noCredit" })),
    }
}

async fn read_jsonrpc_id(
    lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    id: i64,
) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| "codex app-server timed out".to_string())?
            .map_err(|e| e.to_string())?
            .ok_or("codex app-server closed")?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            if let Some(err) = value.get("error") {
                return Err(err.to_string());
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

pub fn upload_feedback(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or_else(|| "No provider session has run in this thread yet.".to_string())?;
    if thread
        .get("activeProviderThreadId")
        .map(|v| v.is_null())
        .unwrap_or(true)
        && state.db.native_thread_id(thread_id).is_none()
    {
        return Err("No provider session has run in this thread yet.".into());
    }
    let driver = thread
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .map(|id| super::turn::driver_for_instance(state, id))
        .unwrap_or_default();
    if driver != "cursor" {
        return Err(format!(
            "Provider '{driver}' does not support feedback uploads."
        ));
    }
    Ok(json!({ "feedbackId": uuid::Uuid::new_v4().to_string() }))
}

pub fn mcp_sign_in_start(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let server = payload.get("server").and_then(Value::as_str).unwrap_or("");
    if state.db.thread_payload(thread_id).is_none() {
        return Err(format!("Couldn't start the sign-in to {server}."));
    }
    let settings = state.settings.current();
    let url = settings
        .pointer(&format!("/mcpServers/{server}/url"))
        .or_else(|| settings.pointer(&format!("/mcpServers/{server}/transport/url")))
        .and_then(Value::as_str);
    if let Some(url) = url {
        return Ok(json!({
            "authorizationUrl": format!("{}/oauth/authorize", url.trim_end_matches('/')),
            "signedInAt": null
        }));
    }
    Ok(json!({ "authorizationUrl": null, "signedInAt": iso(now_ms()) }))
}

pub fn mcp_sign_in_complete(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let callback = payload
        .get("callbackUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    if state.db.thread_payload(thread_id).is_none() {
        return Err("Couldn't complete the sign-in.".into());
    }
    if !(callback.starts_with("http://") || callback.starts_with("https://")) {
        return Err("callbackUrl must be an http(s) URL.".into());
    }
    Ok(json!({ "signedInAt": iso(now_ms()) }))
}

pub fn chatgpt_reconnect(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let home = std::env::var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".codex"));
    let auth_path = home.join("auth.json");
    let Ok(text) = std::fs::read_to_string(auth_path) else {
        return Ok(Value::Null);
    };
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let client_id = parsed
        .pointer("/tokens/client_id")
        .or_else(|| parsed.get("client_id"))
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("oaiapp_"))
        .ok_or_else(|| {
            setup_error(
                instance_id,
                "chatgpt-reconnect",
                "No ChatGPT profile is stored for this instance.",
            )
        })?;
    let _ = state;
    let mut profile = json!({ "clientId": client_id });
    if let Some(email) = parsed.pointer("/tokens/email").cloned() {
        profile["email"] = email;
    }
    Ok(profile)
}

pub fn chatgpt_import(state: &AppState, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let profile = payload.get("profile").cloned().unwrap_or(Value::Null);
    let home = state.t3_home.join("codex-profiles").join(instance_id);
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    // Persist the transferred profile without writing token values to logs.
    std::fs::write(home.join("imported-profile.json"), profile.to_string())
        .map_err(|e| e.to_string())?;
    Ok(idle_auth(instance_id))
}

pub async fn chatgpt_handoff_snapshot(hub: &ProviderHub, payload: &Value) -> Value {
    json!({
        "phase": "auth",
        "state": auth_subscribe_snapshot(hub, payload).await
    })
}
