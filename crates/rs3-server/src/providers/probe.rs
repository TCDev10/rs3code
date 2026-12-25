//! Live provider status probes matching the TypeScript drivers.

use super::acp::AcpClient;
use super::process::{home_dir, http_get, parse_cli_version, run_cmd, which};
use super::{instance_config, InstanceConfig};
use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::Path;

pub async fn probe_instance(state: &AppState, instance_id: &str, driver: &str) -> Value {
    let cfg = instance_config(state, instance_id, driver);
    let checked_at = iso(now_ms());
    if !cfg.enabled {
        return disabled_snapshot(instance_id, driver, &cfg, &checked_at);
    }
    match driver {
        "cursor" => {
            let mut row = probe_cursor(state, &cfg, &checked_at).await;
            if state.settings.current()["providerInstances"][instance_id]["usageAccess"]
                == "allowed"
            {
                row["usageLimits"] = super::cursor::usage(state, &cfg, &checked_at).await;
            }
            row
        }
        "fx" => probe_fx(&cfg, &checked_at).await,
        "opencode" => probe_opencode(&cfg, &checked_at).await,
        "antigravity" => {
            let mut row = probe_antigravity(state, &cfg, &checked_at).await;
            if state.settings.current()["providerInstances"][instance_id]["usageAccess"]
                == "allowed"
            {
                row["usageLimits"] = super::antigravity_install::usage(state, &cfg, &row).await;
            }
            row
        }
        "kiro" => probe_kiro(&cfg, &checked_at).await,
        "pi" => probe_pi(&cfg, &checked_at).await,
        "muse" => probe_muse(&cfg, &checked_at).await,
        "acpRegistry" => probe_acp_registry(&cfg, &checked_at).await,
        _ => disabled_snapshot(instance_id, driver, &cfg, &checked_at),
    }
}

fn disabled_snapshot(
    instance_id: &str,
    driver: &str,
    cfg: &InstanceConfig,
    checked_at: &str,
) -> Value {
    json!({
        "instanceId": instance_id,
        "driver": driver,
        "displayName": cfg.display_name,
        "enabled": false,
        "installed": false,
        "status": "disabled",
        "auth": { "status": "unknown" },
        "checkedAt": checked_at,
        "message": format!("{} is disabled in T3 Code settings.", cfg.display_name),
        "models": [],
        "slashCommands": [],
        "skills": []
    })
}

fn snapshot(
    cfg: &InstanceConfig,
    checked_at: &str,
    installed: bool,
    version: Option<String>,
    status: &str,
    auth: Value,
    message: Option<String>,
    models: Vec<Value>,
) -> Value {
    let mut v = json!({
        "instanceId": cfg.instance_id,
        "driver": cfg.driver,
        "displayName": cfg.display_name,
        "enabled": cfg.enabled,
        "installed": installed,
        "version": version,
        "status": status,
        "auth": auth,
        "checkedAt": checked_at,
        "models": models,
        "slashCommands": [],
        "skills": []
    });
    if let Some(message) = message {
        v["message"] = json!(message);
    }
    v
}

fn missing(cfg: &InstanceConfig, checked_at: &str, binary: &str) -> Value {
    snapshot(
        cfg,
        checked_at,
        false,
        None,
        "error",
        json!({ "status": "unknown" }),
        Some(format!(
            "{} CLI (`{binary}`) was not found on this T3 server host.",
            cfg.display_name
        )),
        vec![],
    )
}

pub(super) async fn version_of(bin: &str) -> Result<(String, Option<String>), String> {
    if which(bin).is_none() && !Path::new(bin).is_file() {
        return Err(format!("missing:{bin}"));
    }
    let out = run_cmd(bin, &["--version"], None, &[], 10_000).await?;
    if out.code != 0 && out.stdout.trim().is_empty() {
        return Err(format!("{bin} --version failed"));
    }
    let text = if out.stdout.trim().is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    Ok((text.clone(), parse_cli_version(&text)))
}

async fn probe_cursor(state: &AppState, cfg: &InstanceConfig, checked_at: &str) -> Value {
    let key = cursor_api_key(state, cfg);
    let endpoint = std::env::var("CURSOR_BACKEND_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| cfg.string("apiEndpoint"))
        .unwrap_or_else(|| "https://api.cursor.com".into());
    let endpoint = endpoint.trim_end_matches('/').to_string();
    let Some(key) = key else {
        return snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unauthenticated" }),
            Some("Sign in with Grok Build or add CURSOR_API_KEY in provider settings.".into()),
            vec![],
        );
    };
    match http_get(&format!("{endpoint}/v1/me"), Some(&key), 15_000).await {
        Ok((status, body)) if (200..300).contains(&status) => {
            let user: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let email = user.get("userEmail").and_then(Value::as_str);
            let models = match http_get(&format!("{endpoint}/v1/models"), Some(&key), 15_000).await
            {
                Ok((s, b)) if (200..300).contains(&s) => cursor_models(&b),
                _ => vec![],
            };
            let mut auth = json!({ "status": "authenticated", "label": "Grok Build API key", "canLogout": true });
            if let Some(email) = email {
                auth["email"] = json!(email);
            }
            snapshot(cfg, checked_at, true, None, "ready", auth, None, models)
        }
        Ok((401, _)) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unauthenticated" }),
            Some("Cursor SDK authentication failed. Check CURSOR_API_KEY.".into()),
            vec![],
        ),
        Ok((status, _)) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(format!("Cursor catalog request returned HTTP {status}.")),
            vec![],
        ),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(format!("Cursor catalog request failed: {err}")),
            vec![],
        ),
    }
}

pub(crate) fn cursor_api_key(state: &AppState, cfg: &InstanceConfig) -> Option<String> {
    use sha2::{Digest, Sha256};
    let explicit = cfg
        .string("apiKey")
        .or_else(|| {
            (cfg.instance_id == "cursor")
                .then(|| std::env::var("CURSOR_API_KEY").ok())
                .flatten()
        })
        .filter(|key| !key.trim().is_empty());
    let binding = cfg.config["credentialBinding"]["id"]
        .as_str()
        .unwrap_or(&cfg.instance_id);
    let account = hex::encode(Sha256::digest(format!("6:cursor{binding}").as_bytes()));
    let stored = || {
        let bytes = crate::integrations::read_secret(state, &format!("provider-auth-{account}"))?;
        let record = serde_json::from_slice::<Value>(&bytes).ok()?;
        if record["version"] != 1
            || record["apiKeyExpiresAtMs"]
                .as_i64()
                .is_some_and(|expires| expires <= crate::auth::now_ms())
        {
            return None;
        }
        record["apiKey"]
            .as_str()
            .filter(|key| !key.trim().is_empty())
            .map(str::to_owned)
    };
    explicit.or_else(stored)
}

fn cursor_models(body: &str) -> Vec<Value> {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    parsed
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let slug = m.get("id").and_then(Value::as_str)?;
            Some(json!({
                "slug": slug,
                "name": m.get("displayName").and_then(Value::as_str).unwrap_or(slug),
                "isCustom": false,
                "capabilities": { "optionDescriptors": [] }
            }))
        })
        .collect()
}

async fn probe_fx(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = cfg.binary("fx");
    match version_of(&bin).await {
        Err(err) if err.starts_with("missing:") => missing(cfg, checked_at, &bin),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            default_model("default", "Default"),
        ),
        Ok((_, version)) => {
            let status = run_cmd(&bin, &["status", "--json"], None, &[], 10_000)
                .await
                .ok();
            let parsed = status
                .as_ref()
                .and_then(|o| serde_json::from_str::<Value>(o.stdout.trim()).ok());
            let auth_method = parsed
                .as_ref()
                .and_then(|v| v.get("auth"))
                .and_then(Value::as_str);
            let auth = match auth_method {
                Some("missing") => json!({ "status": "unauthenticated" }),
                Some(method) if !method.is_empty() => {
                    json!({ "status": "authenticated", "label": method })
                }
                _ => json!({ "status": "unknown" }),
            };
            let models_out = run_cmd(&bin, &["models", "--json"], None, &[], 10_000)
                .await
                .ok();
            let mut models = default_model("default", "Default");
            if let Some(ids) = models_out
                .as_ref()
                .and_then(|o| serde_json::from_str::<Value>(o.stdout.trim()).ok())
                .and_then(|v| v.get("ids").cloned())
                .and_then(|v| v.as_array().cloned())
            {
                for id in ids {
                    if let Some(id) = id.as_str() {
                        models.push(json!({
                            "slug": id,
                            "name": id,
                            "isCustom": false,
                            "capabilities": { "optionDescriptors": [] }
                        }));
                    }
                }
            }
            let ready = auth.get("status").and_then(Value::as_str) != Some("unauthenticated");
            snapshot(
                cfg,
                checked_at,
                true,
                version,
                if ready { "ready" } else { "warning" },
                auth,
                if ready {
                    None
                } else {
                    Some("Signed out. Run `fx login` on this machine.".into())
                },
                models,
            )
        }
    }
}

async fn probe_opencode(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = cfg.binary("opencode");
    let version = match version_of(&bin).await {
        Err(err)
            if err.starts_with("missing:")
                && cfg.string("serverUrl").unwrap_or_default().is_empty() =>
        {
            return missing(cfg, checked_at, &bin);
        }
        Err(_) => None,
        Ok((_, v)) => v,
    };
    if let Some(url) = cfg.string("serverUrl").filter(|v| !v.is_empty()) {
        return probe_opencode_server(cfg, checked_at, version, url.trim_end_matches('/')).await;
    }
    snapshot(
        cfg,
        checked_at,
        true,
        version,
        "ready",
        json!({ "status": "unknown" }),
        None,
        default_model("default", "OpenCode default"),
    )
}

async fn probe_opencode_server(
    cfg: &InstanceConfig,
    checked_at: &str,
    version: Option<String>,
    url: &str,
) -> Value {
    let client = super::http_client();
    let password = cfg.string("serverPassword");
    let get = |path: &str| {
        let request = client.get(format!("{url}/{path}"));
        if let Some(password) = &password {
            request.basic_auth("opencode", Some(password))
        } else {
            request
        }
    };
    let (health, info) = tokio::join!(get("global/health").send(), get("api/info").send());
    let health = match health {
        Ok(response) if response.status().is_success() => response.json::<Value>().await.ok(),
        _ => None,
    };
    let info = match info {
        Ok(response) if response.status().is_success() => response.json::<Value>().await.ok(),
        _ => None,
    };
    let ok = health.is_some() || info.is_some();
    if !ok {
        return snapshot(
            cfg,
            checked_at,
            true,
            version,
            "error",
            json!({ "status": "unknown" }),
            Some(format!(
                "OpenCode server at {url} did not answer a health check."
            )),
            vec![],
        );
    }
    let v2 = info.as_ref().and_then(|row| row.get("data").or(Some(row)));
    let server = v2
        .or(health.as_ref())
        .and_then(|row| row["version"].as_str())
        .map(str::to_owned);
    let path = if v2.is_some() {
        "api/model"
    } else {
        "provider"
    };
    let models = match get(path).send().await {
        Ok(response) if response.status().is_success() => response
            .text()
            .await
            .ok()
            .map(|body| opencode_models(&body))
            .unwrap_or_else(|| default_model("default", "OpenCode default")),
        _ => default_model("default", "OpenCode default"),
    };
    let mut row = snapshot(
        cfg,
        checked_at,
        true,
        server.or_else(|| version.clone()),
        "ready",
        json!({"status":"authenticated"}),
        None,
        models,
    );
    let local = url::Url::parse(url)
        .ok()
        .is_some_and(|url| matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
    if local {
        row["installedVersion"] = json!(version);
    }
    row
}

fn opencode_models(body: &str) -> Vec<Value> {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let mut models = Vec::new();
    let providers = parsed
        .get("all")
        .or_else(|| parsed.get("providers"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for provider in providers {
        let pid = provider
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("opencode");
        if let Some(map) = provider.get("models").and_then(Value::as_object) {
            for (id, model) in map {
                models.push(json!({
                    "slug": format!("{pid}/{id}"),
                    "name": model.get("name").and_then(Value::as_str).unwrap_or(id),
                    "subProvider": pid,
                    "isCustom": false,
                    "capabilities": { "optionDescriptors": [] }
                }));
            }
        }
    }
    if models.is_empty() {
        default_model("default", "OpenCode default")
    } else {
        models
    }
}

async fn probe_antigravity(state: &AppState, cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = super::antigravity_install::binary(state, cfg);
    match version_of(&bin).await {
        Err(err) if err.starts_with("missing:") => missing(cfg, checked_at, &bin),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            vec![],
        ),
        Ok((_, version)) => snapshot(
            cfg,
            checked_at,
            true,
            version,
            "ready",
            json!({ "status": "unknown", "type": "oauth-personal" }),
            None,
            default_model("default", "Antigravity default"),
        ),
    }
}

async fn probe_kiro(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = cfg.binary("kiro-cli");
    match version_of(&bin).await {
        Err(err) if err.starts_with("missing:") => missing(cfg, checked_at, &bin),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            default_model("default", "Kiro default"),
        ),
        Ok((_, version)) => {
            let whoami = run_cmd(&bin, &["whoami", "--format", "json"], None, &[], 10_000)
                .await
                .ok();
            let auth = kiro_auth(whoami.as_ref());
            let listed = run_cmd(
                &bin,
                &["chat", "--list-models", "--format", "json"],
                None,
                &[],
                10_000,
            )
            .await
            .ok();
            let models = kiro_models(listed.as_ref());
            let unauth = auth.get("status").and_then(Value::as_str) == Some("unauthenticated");
            snapshot(
                cfg,
                checked_at,
                true,
                version,
                if unauth { "warning" } else { "ready" },
                auth,
                if unauth {
                    Some("Kiro is signed out. Run `kiro-cli login` on this machine.".into())
                } else {
                    None
                },
                models,
            )
        }
    }
}

fn kiro_auth(output: Option<&super::process::CmdOut>) -> Value {
    let Some(output) = output else {
        return json!({ "status": "unknown" });
    };
    if output.code != 0 {
        return if output.stdout.contains("\"account\":null") {
            json!({ "status": "unauthenticated" })
        } else {
            json!({ "status": "unknown" })
        };
    }
    let first = output.stdout.trim().lines().next().unwrap_or("");
    let parsed: Value = serde_json::from_str(first).unwrap_or(Value::Null);
    if parsed.get("accountType").and_then(Value::as_str) == Some("ApiKey")
        || std::env::var("KIRO_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_some()
    {
        return json!({ "status": "authenticated", "type": "api_key", "label": "Kiro API key" });
    }
    let mut auth = json!({ "status": "authenticated", "label": "Kiro account" });
    if let Some(email) = parsed.get("email").and_then(Value::as_str) {
        auth["email"] = json!(email);
    }
    auth
}

fn kiro_models(output: Option<&super::process::CmdOut>) -> Vec<Value> {
    let Some(output) = output.filter(|o| o.code == 0) else {
        return default_model("default", "Kiro default");
    };
    let parsed: Value = serde_json::from_str(output.stdout.trim()).unwrap_or(Value::Null);
    let Some(list) = parsed.get("models").and_then(Value::as_array) else {
        return default_model("default", "Kiro default");
    };
    if list.is_empty() {
        return default_model("default", "Kiro default");
    }
    let default_id = parsed
        .get("default_model")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let mut models = vec![json!({
        "slug": "default",
        "name": "Kiro default",
        "aliases": [default_id],
        "isCustom": false,
        "isDefault": true,
        "capabilities": { "optionDescriptors": [] }
    })];
    for model in list {
        let id = model.get("model_id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || id == default_id {
            continue;
        }
        models.push(json!({
            "slug": id,
            "name": model.get("model_name").and_then(Value::as_str).unwrap_or(id),
            "isCustom": false,
            "capabilities": { "optionDescriptors": [] }
        }));
    }
    models
}

async fn probe_pi(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = cfg.binary("pi");
    match version_of(&bin).await {
        Err(err) if err.starts_with("missing:") => missing(cfg, checked_at, &bin),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            default_model("default", "Pi default"),
        ),
        Ok((_, version)) => match pi_inventory(&bin).await {
            Ok((models, authenticated)) => snapshot(
                cfg,
                checked_at,
                true,
                version,
                if models.is_empty() {
                    "warning"
                } else {
                    "ready"
                },
                json!({ "status": if authenticated { "authenticated" } else { "unauthenticated" } }),
                None,
                if models.is_empty() {
                    default_model("default", "Pi default")
                } else {
                    models
                },
            ),
            Err(err) => snapshot(
                cfg,
                checked_at,
                true,
                version,
                "warning",
                json!({ "status": "unknown" }),
                Some(err),
                default_model("default", "Pi default"),
            ),
        },
    }
}

async fn pi_inventory(bin: &str) -> Result<(Vec<Value>, bool), String> {
    use super::process::write_line;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;
    let mut child = Command::new(bin)
        .args(["--mode", "rpc", "--no-session", "--offline"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start pi rpc: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("pi stdin missing")?;
    let stdout = child.stdout.take().ok_or("pi stdout missing")?;
    let mut lines = BufReader::new(stdout).lines();
    write_line(&mut stdin, r#"{"id":"t3-0","type":"get_state"}"#).await?;
    let state = read_pi_response(&mut lines, "t3-0").await?;
    write_line(&mut stdin, r#"{"id":"t3-1","type":"get_available_models"}"#).await?;
    let models_data = read_pi_response(&mut lines, "t3-1").await?;
    let _ = child.kill().await;
    let authenticated = state.get("model").is_some()
        || models_data
            .get("models")
            .and_then(Value::as_array)
            .map(|m| !m.is_empty())
            .unwrap_or(false);
    let mut models = default_model("default", "Pi default");
    if let Some(list) = models_data.get("models").and_then(Value::as_array) {
        for model in list {
            let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
            let id = model.get("id").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || id.is_empty() {
                continue;
            }
            let slug = format!("{provider}/{id}");
            models.push(json!({
                "slug": slug,
                "name": model.get("name").and_then(Value::as_str).unwrap_or(&slug),
                "subProvider": provider,
                "isCustom": false,
                "capabilities": { "optionDescriptors": [] }
            }));
        }
    }
    Ok((models, authenticated))
}

async fn read_pi_response(
    lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    id: &str,
) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(left, lines.next_line())
            .await
            .map_err(|_| "pi rpc timed out".to_string())?
            .map_err(|e| e.to_string())?
            .ok_or("pi rpc closed")?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("response")
            && value.get("id").and_then(Value::as_str) == Some(id)
        {
            if value.get("success").and_then(Value::as_bool) == Some(true) {
                return Ok(value.get("data").cloned().unwrap_or(Value::Null));
            }
            return Err(value
                .get("error")
                .map(|e| e.to_string())
                .unwrap_or_else(|| "pi rpc failed".into()));
        }
    }
}

async fn probe_muse(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let bin = cfg.binary("muse");
    match version_of(&bin).await {
        Err(err) if err.starts_with("missing:") => missing(cfg, checked_at, &bin),
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            vec![],
        ),
        Ok((text, version)) => {
            if text.contains("installed binary is missing") {
                return snapshot(
                    cfg,
                    checked_at,
                    true,
                    version,
                    "error",
                    json!({ "status": "unknown" }),
                    Some("Muse Code has not finished installing. Run `muse --version` on this T3 server host, then refresh its status.".into()),
                    vec![],
                );
            }
            snapshot(
                cfg,
                checked_at,
                true,
                version,
                "ready",
                json!({ "status": "unknown" }),
                None,
                default_model("default", "Muse default"),
            )
        }
    }
}

async fn probe_acp_registry(cfg: &InstanceConfig, checked_at: &str) -> Value {
    let command = cfg
        .string("commandPath")
        .filter(|v| !v.is_empty())
        .or_else(|| cfg.string("agentId").filter(|v| !v.is_empty()));
    let Some(command) = command else {
        return snapshot(
            cfg,
            checked_at,
            false,
            None,
            "warning",
            json!({ "status": "unknown" }),
            Some("Choose an ACP Registry agent or a local command.".into()),
            vec![],
        );
    };
    if which(&command).is_none() && !Path::new(&command).is_file() {
        return missing(cfg, checked_at, &command);
    }
    let cwd = home_dir();
    match AcpClient::spawn(&command, &[], &cwd).await {
        Ok(mut client) => match client.initialize().await {
            Ok(init) => {
                client.shutdown().await;
                let version = init
                    .pointer("/agentInfo/version")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                snapshot(
                    cfg,
                    checked_at,
                    true,
                    version,
                    "ready",
                    json!({ "status": "unknown" }),
                    None,
                    default_model("default", "Default"),
                )
            }
            Err(err) => {
                client.shutdown().await;
                snapshot(
                    cfg,
                    checked_at,
                    true,
                    None,
                    "error",
                    json!({ "status": "unauthenticated" }),
                    Some(err),
                    vec![],
                )
            }
        },
        Err(err) => snapshot(
            cfg,
            checked_at,
            true,
            None,
            "error",
            json!({ "status": "unknown" }),
            Some(err),
            vec![],
        ),
    }
}

fn default_model(slug: &str, name: &str) -> Vec<Value> {
    vec![json!({
        "slug": slug,
        "name": name,
        "isCustom": false,
        "isDefault": true,
        "capabilities": { "optionDescriptors": [] }
    })]
}
