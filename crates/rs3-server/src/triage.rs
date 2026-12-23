//! In-app triage session files and composer prompt.

use crate::auth::{iso, now_ms};
use serde_json::{json, Value};
use std::path::Path;

const PLAYBOOK: &str = include_str!("../assets/triage-playbook.md");

pub fn prepare(t3_home: &Path, input: &Value) -> Result<Value, String> {
    let state_dir = t3_home.join("userdata");
    let stamp = iso(now_ms()).replace(':', "-").replace('.', "-");
    let session_dir = state_dir.join("triage").join(&stamp);
    std::fs::create_dir_all(&session_dir).map_err(|e| e.to_string())?;
    let context_path = session_dir.join("context.md");
    let prompt_path = session_dir.join("triage-playbook.md");
    let client = describe_client(input.get("client"));
    let context = format!(
        "# T3 Code triage context\n\nGenerated at: {}\nStarted from: the T3 Code app ({client})\nOS: {} {}\nServer: running (pid {}, version {})\nState directory: {}\nDatabase: {}\nSettings: {}\nLogs: {}\nTrace: {}\nSecrets: {}\n",
        iso(now_ms()),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        state_dir.display(),
        state_dir.join("statev2.sqlite").display(),
        state_dir.join("settings.json").display(),
        state_dir.join("logs").display(),
        state_dir.join("logs").join("server.trace.ndjson").display(),
        t3_home.join("secrets").display(),
    );
    std::fs::write(&context_path, context).map_err(|e| e.to_string())?;
    let seed = format!(
        "A T3 Code user is having a problem with their install and started this session from the T3 Code app.\n\nMachine facts (versions, OS, paths, server liveness) are in the triage context file:\n\n    {}\n\n{PLAYBOOK}",
        context_path.display()
    );
    std::fs::write(&prompt_path, seed).map_err(|e| e.to_string())?;
    Ok(json!({ "prompt": format!("Read {} and follow it. ", composer_file_link(&prompt_path)) }))
}

fn describe_client(client: Option<&Value>) -> String {
    let Some(client) = client else { return "an unknown client".into() };
    [
        client.get("label").and_then(Value::as_str).unwrap_or("an unknown client").to_string(),
        client.get("appVersion").and_then(Value::as_str).map(|v| format!("version {v}")).unwrap_or_default(),
        client.get("os").and_then(Value::as_str).map(|v| format!("on {v}")).unwrap_or_default(),
        client.get("browser").and_then(Value::as_str).map(|v| format!("in {v}")).unwrap_or_default(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ")
}

fn composer_file_link(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("triage-playbook.md");
    let dest = raw.replace('\\', "/");
    format!("[{name}]({dest})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_session_files_and_prompt() {
        let dir = std::env::temp_dir().join(format!("rs3-triage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        let result = prepare(&dir, &json!({ "client": { "label": "Desktop" } })).unwrap();
        let prompt = result["prompt"].as_str().unwrap();
        assert!(prompt.contains("triage-playbook.md"));
        let triage_root = dir.join("userdata").join("triage");
        assert!(triage_root.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
