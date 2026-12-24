//! Agent tools listing and MCP servers read from provider config files.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub fn list_tools(settings: &Value, providers: &[Value], input: &Value) -> Value {
    let project_id = input.get("projectId").and_then(Value::as_str);
    let mcp_servers = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let disabled_skills: Vec<String> = settings
        .get("disabledSkills")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let project_overrides = project_id.and_then(|id| {
        settings
            .pointer(&format!("/projectSettingsOverrides/{id}/mcpServers"))
            .and_then(Value::as_object)
    });
    let mut servers: Vec<Value> = mcp_servers
        .iter()
        .map(|(name, server)| {
            let transport = server.get("transport").cloned().unwrap_or(json!({}));
            let own = project_overrides
                .map(|o| o.contains_key(name))
                .unwrap_or(false)
                && project_overrides
                    .and_then(|o| o.get(name))
                    .and_then(|s| s.get("transport"))
                    .is_some();
            json!({
                "name": name,
                "summary": transport_summary(&transport),
                "definedBy": if own { "project" } else { "settings" },
                "settingsEnabled": server.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "enabled": server.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            })
        })
        .collect();
    servers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut skills: HashMap<String, Value> = HashMap::new();
    for provider in providers {
        let instance = provider
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if instance.is_empty() {
            continue;
        }
        if let Some(list) = provider.get("skills").and_then(Value::as_array) {
            for skill in list {
                if skill.get("enabled") == Some(&Value::Bool(false)) {
                    continue;
                }
                let name = skill.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let key = name.to_lowercase();
                let entry = skills.entry(key).or_insert_with(|| {
                    json!({
                        "name": name,
                        "providers": [],
                    })
                });
                if let Some(desc) = skill.get("description").and_then(Value::as_str) {
                    entry["description"] = json!(desc);
                }
                if let Some(arr) = entry.get_mut("providers").and_then(Value::as_array_mut) {
                    if !arr.iter().any(|v| v.as_str() == Some(instance.as_str())) {
                        arr.push(json!(instance));
                    }
                }
            }
        }
    }
    let mut skill_list: Vec<Value> = skills
        .into_values()
        .map(|mut skill| {
            let name = skill["name"].as_str().unwrap_or("").to_string();
            let disabled = disabled_skills
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&name));
            skill["settingsEnabled"] = json!(!disabled);
            skill["enabled"] = json!(!disabled);
            skill
        })
        .collect();
    skill_list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json!({ "mcpServers": servers, "skills": skill_list })
}

pub fn agent_mcp_servers() -> Value {
    let home = home_dir();
    let files = [
        (
            "Claude",
            "claudeAgent",
            env_dir("CLAUDE_CONFIG_DIR", &home).join(".claude.json"),
            ConfigKind::Claude,
        ),
        (
            "Codex",
            "codex",
            env_dir("CODEX_HOME", &home.join(".codex")).join("config.toml"),
            ConfigKind::Codex,
        ),
        (
            "Grok Build",
            "cursor",
            env_dir("CURSOR_CONFIG_DIR", &home.join(".cursor")).join("mcp.json"),
            ConfigKind::Json,
        ),
        (
            "Kiro",
            "kiro",
            home.join(".kiro").join("settings").join("mcp.json"),
            ConfigKind::Json,
        ),
        (
            "Antigravity",
            "antigravity",
            home.join(".gemini")
                .join("antigravity")
                .join("mcp_config.json"),
            ConfigKind::Json,
        ),
        (
            "fx",
            "fx",
            env_dir("FX_HOME", &home.join(".fx")).join("mcp.json"),
            ConfigKind::Json,
        ),
    ];
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    for (agent, driver, path, kind) in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let found = match kind {
            ConfigKind::Claude => parse_claude(&text),
            ConfigKind::Codex => parse_codex(&text),
            ConfigKind::Json => parse_mcp_json(&text),
        };
        for server in found {
            let key = server_key(&server);
            let source = json!({
                "agent": agent,
                "driver": driver,
                "file": tilde(&home, &path),
            });
            if let Some(existing) = merged.get_mut(&key) {
                if let Some(sources) = existing.get_mut("sources").and_then(Value::as_array_mut) {
                    sources.push(source);
                }
            } else {
                let mut listed = server;
                listed["sources"] = json!([source]);
                merged.insert(key, listed);
            }
        }
    }
    json!({ "servers": merged.into_values().collect::<Vec<_>>() })
}

enum ConfigKind {
    Claude,
    Codex,
    Json,
}

fn home_dir() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn env_dir(var: &str, fallback: &Path) -> PathBuf {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback.to_path_buf())
}

fn tilde(home: &Path, path: &Path) -> String {
    let home_s = home.to_string_lossy();
    let path_s = path.to_string_lossy();
    if path_s == home_s {
        "~".into()
    } else if let Some(rest) =
        path_s.strip_prefix(&format!("{home_s}{}", std::path::MAIN_SEPARATOR))
    {
        format!("~/{rest}").replace('\\', "/")
    } else if let Some(rest) = path_s.strip_prefix(&format!("{home_s}/")) {
        format!("~/{rest}")
    } else {
        path_s.into_owned()
    }
}

fn transport_summary(transport: &Value) -> String {
    if transport.get("type").and_then(Value::as_str) == Some("stdio") {
        let mut parts = vec![transport
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()];
        if let Some(args) = transport.get("args").and_then(Value::as_array) {
            parts.extend(args.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        parts.join(" ")
    } else {
        transport
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

fn parse_mcp_json(text: &str) -> Vec<Value> {
    let Ok(file) = serde_json::from_str::<Value>(&strip_jsonc(text)) else {
        return Vec::new();
    };
    json_servers(file.get("mcpServers"), None)
}

fn parse_claude(text: &str) -> Vec<Value> {
    let Ok(file) = serde_json::from_str::<Value>(&strip_jsonc(text)) else {
        return Vec::new();
    };
    let mut out = json_servers(file.get("mcpServers"), None);
    if let Some(projects) = file.get("projects").and_then(Value::as_object) {
        for (folder, project) in projects {
            out.extend(json_servers(project.get("mcpServers"), Some(folder)));
        }
    }
    out
}

fn parse_codex(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut current: Option<(String, Map<String, Value>)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("[mcp_servers.") && line.ends_with(']') {
            if let Some((name, fields)) = current.take() {
                if let Some(server) = codex_server(&name, &fields) {
                    out.push(server);
                }
            }
            let name = line
                .trim_start_matches("[mcp_servers.")
                .trim_end_matches(']')
                .trim_matches('"')
                .to_string();
            current = Some((name, Map::new()));
            continue;
        }
        if line.starts_with('[') {
            if let Some((name, fields)) = current.take() {
                if let Some(server) = codex_server(&name, &fields) {
                    out.push(server);
                }
            }
            continue;
        }
        let Some((_, fields)) = current.as_mut() else {
            continue;
        };
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key.trim().to_string(), parse_toml_value(value.trim()));
        }
    }
    if let Some((name, fields)) = current {
        if let Some(server) = codex_server(&name, &fields) {
            out.push(server);
        }
    }
    out
}

fn parse_toml_value(raw: &str) -> Value {
    let trimmed = raw.trim().trim_end_matches(',');
    if trimmed.eq_ignore_ascii_case("true") {
        json!(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        json!(false)
    } else if (trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
    {
        json!(trimmed[1..trimmed.len() - 1].to_string())
    } else if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        json!(inner
            .split(',')
            .filter_map(|part| {
                let v = parse_toml_value(part.trim());
                v.as_str().map(|s| json!(s)).or(Some(v))
            })
            .collect::<Vec<_>>())
    } else {
        json!(trimmed)
    }
}

fn codex_server(name: &str, fields: &Map<String, Value>) -> Option<Value> {
    let mut values_to_enter = Vec::new();
    if let Some(command) = fields.get("command").and_then(Value::as_str) {
        let args = fields.get("args").cloned().unwrap_or(json!([]));
        let env = redact_map(fields.get("env"), &mut values_to_enter, |n| n.to_string());
        return Some(json!({
            "name": name,
            "transport": { "type": "stdio", "command": command, "args": args, "env": env },
            "valuesToEnter": values_to_enter,
            "dropped": [],
        }));
    }
    let url = fields.get("url").and_then(Value::as_str)?;
    let headers = redact_map(fields.get("http_headers"), &mut values_to_enter, |n| {
        format!("{n} header")
    });
    Some(json!({
        "name": name,
        "transport": { "type": "http", "url": url, "headers": headers },
        "valuesToEnter": values_to_enter,
        "dropped": [],
    }))
}

fn json_servers(servers: Option<&Value>, project: Option<&str>) -> Vec<Value> {
    let Some(obj) = servers.and_then(Value::as_object) else {
        return Vec::new();
    };
    obj.iter()
        .filter_map(|(name, entry)| json_entry(name, entry, project))
        .collect()
}

fn json_entry(name: &str, entry: &Value, project: Option<&str>) -> Option<Value> {
    let obj = entry.as_object()?;
    let mut values_to_enter = Vec::new();
    let dropped: Vec<&str> = obj
        .keys()
        .filter(|k| {
            !matches!(
                k.as_str(),
                "type"
                    | "command"
                    | "args"
                    | "env"
                    | "url"
                    | "serverUrl"
                    | "httpUrl"
                    | "headers"
                    | "disabled"
                    | "enabled"
            )
        })
        .map(String::as_str)
        .collect();
    if obj.get("type").and_then(Value::as_str) == Some("sse") {
        return Some(json!({
            "name": name,
            "unsupported": "sse",
            "valuesToEnter": values_to_enter,
            "dropped": dropped,
        }));
    }
    if let Some(command) = obj.get("command").and_then(Value::as_str) {
        let args = obj.get("args").cloned().unwrap_or(json!([]));
        let env = redact_map(obj.get("env"), &mut values_to_enter, |n| n.to_string());
        let server = json!({
            "name": name,
            "transport": { "type": "stdio", "command": command, "args": args, "env": env },
            "valuesToEnter": values_to_enter,
            "dropped": dropped,
        });
        let _ = project;
        return Some(server);
    }
    let url = obj
        .get("url")
        .or_else(|| obj.get("serverUrl"))
        .or_else(|| obj.get("httpUrl"))
        .and_then(Value::as_str)?;
    let headers = redact_map(obj.get("headers"), &mut values_to_enter, |n| {
        format!("{n} header")
    });
    Some(json!({
        "name": name,
        "transport": { "type": "http", "url": url, "headers": headers },
        "valuesToEnter": values_to_enter,
        "dropped": dropped,
    }))
}

fn redact_map(
    value: Option<&Value>,
    values_to_enter: &mut Vec<String>,
    label: impl Fn(&str) -> String,
) -> Value {
    let Some(obj) = value.and_then(Value::as_object) else {
        return json!([]);
    };
    let mut out = Vec::new();
    for (name, raw) in obj {
        let Some(text) = raw.as_str() else { continue };
        if is_plain_reference(text) {
            out.push(json!({ "name": name, "value": text, "sensitive": false }));
        } else {
            values_to_enter.push(label(name));
            out.push(json!({ "name": name, "value": "", "sensitive": true }));
        }
    }
    json!(out)
}

fn is_plain_reference(value: &str) -> bool {
    let rest = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("Basic "))
        .or_else(|| value.strip_prefix("Token "))
        .unwrap_or(value);
    let Some(inner) = rest.strip_prefix("${").and_then(|s| s.strip_suffix('}')) else {
        return false;
    };
    let name = inner.strip_prefix("env:").unwrap_or(inner);
    !name.is_empty()
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn server_key(server: &Value) -> String {
    format!(
        "{}|{}|{}",
        server.get("name").and_then(Value::as_str).unwrap_or(""),
        server
            .pointer("/transport/type")
            .and_then(Value::as_str)
            .unwrap_or(""),
        server
            .pointer("/transport/command")
            .or_else(|| server.pointer("/transport/url"))
            .and_then(Value::as_str)
            .unwrap_or("")
    )
}

fn strip_jsonc(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if c == '"' && !in_str {
            in_str = true;
            out.push(c);
            continue;
        }
        if c == '"' && in_str {
            in_str = false;
            out.push(c);
            continue;
        }
        if in_str {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            while let Some(n) = chars.next() {
                if n == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_settings_mcp_servers() {
        let settings = json!({
            "mcpServers": {
                "docs": { "enabled": true, "transport": { "type": "stdio", "command": "npx", "args": ["docs"] } }
            }
        });
        let listed = list_tools(&settings, &[], &json!({}));
        assert_eq!(listed["mcpServers"][0]["name"], "docs");
        assert_eq!(listed["mcpServers"][0]["summary"], "npx docs");
    }

    #[test]
    fn redacts_written_mcp_env_values() {
        let servers = parse_mcp_json(
            r#"{ "mcpServers": { "x": { "command": "run", "env": { "TOKEN": "secret-value", "REF": "${TOKEN}" } } } }"#,
        );
        let encoded = serde_json::to_string(&servers).unwrap();
        assert!(!encoded.contains("secret-value"));
        assert!(encoded.contains("${TOKEN}"));
    }
}
