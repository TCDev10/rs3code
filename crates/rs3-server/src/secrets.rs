//! Secret source checks and pending secret / feedback answers. Values never leave this module in RPC results.

use crate::auth::{iso, now_ms};
use crate::db::Database;
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub fn check_source(settings: &Value, source: &Value) -> Value {
    let provider = source.get("provider").and_then(Value::as_str).unwrap_or("");
    let reference = source
        .get("reference")
        .and_then(Value::as_str)
        .unwrap_or("");
    let label = provider_label(settings, provider);
    match read_secret(settings, provider, reference) {
        Some(value) if !value.trim().is_empty() => json!({ "_tag": "Resolved" }),
        _ => json!({
            "_tag": "Failed",
            "detail": format!(
                "Could not read this secret from \"{label}\". Check the provider's settings and that its store is unlocked."
            ),
        }),
    }
}

fn provider_label(settings: &Value, provider: &str) -> String {
    settings
        .pointer(&format!("/secretProviders/{provider}/label"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider)
        .to_string()
}

fn read_secret(settings: &Value, provider: &str, reference: &str) -> Option<String> {
    if provider.is_empty() || reference.is_empty() {
        return None;
    }
    let config = settings.pointer(&format!("/secretProviders/{provider}"))?;
    let kind = config.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "one_password" => read_one_password(config, reference),
        _ => None,
    }
}

fn read_one_password(config: &Value, reference: &str) -> Option<String> {
    if !reference.starts_with("op://") {
        return None;
    }
    let account = config
        .pointer("/config/account")
        .and_then(Value::as_str)
        .unwrap_or("");
    if account.is_empty() {
        return None;
    }
    let mut cmd = std::process::Command::new("op");
    cmd.args([
        "--cache=false",
        "read",
        "--account",
        account,
        "--no-newline",
        reference,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .map(|s| s.trim().to_string())
}

pub fn answer_secret(
    db: &Database,
    t3_home: &Path,
    settings: &Value,
    input: &Value,
) -> Result<(), Value> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let turn_item_id = input
        .get("turnItemId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let answer = input.get("answer").cloned().unwrap_or(Value::Null);
    let Some((item, status, run_id, node_id, payload)) =
        db.turn_item_record(thread_id, turn_item_id)
    else {
        return Err(secret_error("not_found"));
    };
    if item != "secret_request" {
        return Err(secret_error("not_found"));
    }
    let secret_status = payload
        .get("secretStatus")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    if secret_status != "pending" {
        return Err(secret_error("already_answered"));
    }
    if run_id.is_empty() || node_id.is_empty() {
        return Err(secret_error("not_found"));
    }
    if db.run_terminal(&run_id) {
        return Err(secret_error("agent_stopped"));
    }
    let answer_type = answer.get("type").and_then(Value::as_str).unwrap_or("");
    let next_status = if answer_type == "decline" {
        "declined"
    } else {
        store_secret_answer(
            t3_home,
            thread_id,
            turn_item_id,
            &payload,
            &answer,
            settings,
        )?;
        "saved"
    };
    let mut next = payload;
    next["secretStatus"] = json!(next_status);
    if db
        .update_turn_item(
            thread_id,
            turn_item_id,
            &next,
            if next_status == "declined" {
                "completed"
            } else {
                "completed"
            },
        )
        .is_err()
    {
        return Err(secret_error("record_failed"));
    }
    let _ = status;
    Ok(())
}

fn store_secret_answer(
    t3_home: &Path,
    thread_id: &str,
    turn_item_id: &str,
    payload: &Value,
    answer: &Value,
    settings: &Value,
) -> Result<(), Value> {
    let dir = t3_home.join("secrets").join("secret-requests");
    let _ = std::fs::create_dir_all(&dir);
    let values = if let Some(secret) = answer.get("secret").and_then(Value::as_str) {
        if payload.get("fields").is_some() {
            return Err(secret_error("fields_mismatch"));
        }
        json!({ "value": secret })
    } else if let Some(values) = answer.get("values") {
        let Some(fields) = payload.get("fields").and_then(Value::as_array) else {
            return Err(secret_error("fields_mismatch"));
        };
        if values.as_object().map(|o| o.len()).unwrap_or(0) != fields.len() {
            return Err(secret_error("fields_mismatch"));
        }
        for field in fields {
            let name = field.get("name").and_then(Value::as_str).unwrap_or("");
            if values
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                return Err(secret_error("fields_mismatch"));
            }
        }
        values.clone()
    } else if let Some(reference) = answer.get("reference") {
        let provider = reference
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        let path = reference
            .get("reference")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(secret) = read_secret(settings, provider, path).filter(|s| !s.trim().is_empty())
        else {
            return Err(json!({
                "_tag": "SecretRequestError",
                "reason": "reference_unreadable",
                "provider": provider,
            }));
        };
        json!({ "value": secret })
    } else {
        return Err(secret_error("fields_mismatch"));
    };
    let path = secret_store_path(&dir, thread_id, turn_item_id);
    let body = json!({
        "threadId": thread_id,
        "turnItemId": turn_item_id,
        "savedAt": now_ms(),
        "values": values,
    });
    std::fs::write(path, body.to_string()).map_err(|_| secret_error("store_failed"))?;
    Ok(())
}

fn secret_store_path(dir: &Path, thread_id: &str, turn_item_id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(thread_id.as_bytes());
    hasher.update([0]);
    hasher.update(turn_item_id.as_bytes());
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    dir.join(format!("secret-request-{}.json", &hex[..32]))
}

pub fn answer_feedback(db: &Database, input: &Value) -> Result<(), Value> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let turn_item_id = input
        .get("turnItemId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let answer = input.get("answer").and_then(Value::as_str).unwrap_or("");
    let Some((item_type, status, run_id, node_id, mut payload)) =
        db.turn_item_record(thread_id, turn_item_id)
    else {
        return Err(feedback_error("not_found"));
    };
    if item_type != "feedback_request"
        || run_id.is_empty()
        || node_id.is_empty()
        || !turn_item_id.starts_with("turn-item:feedback-request:")
    {
        return Err(feedback_error("not_found"));
    }
    if payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or(thread_id)
        != thread_id
    {
        return Err(feedback_error("not_found"));
    }
    let feedback_status = payload
        .get("feedbackStatus")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    if feedback_status != "pending" || status != "waiting" {
        return Err(feedback_error("already_answered"));
    }
    let report_id = turn_item_id.trim_start_matches("turn-item:feedback-request:");
    let next = if answer == "decline" {
        "declined"
    } else if answer == "send" {
        let preview = payload.get("preview").cloned().unwrap_or(json!({}));
        let include = input.get("includeConversation").and_then(Value::as_bool) == Some(true);
        let trace = if include {
            payload
                .get("conversationTrace")
                .cloned()
                .or_else(|| preview.get("trace").cloned())
        } else {
            preview.get("trace").cloned()
        };
        let _ = db.insert_agent_feedback(
            report_id,
            thread_id,
            &run_id,
            &iso(now_ms()),
            preview
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("problem"),
            preview
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("feedback"),
            preview
                .get("expected")
                .and_then(Value::as_str)
                .unwrap_or(""),
            preview.get("actual").and_then(Value::as_str).unwrap_or(""),
            preview
                .get("workaround")
                .and_then(Value::as_str)
                .unwrap_or(""),
            true,
            trace.as_ref().map(|t| t.to_string()).as_deref(),
            "mcp",
        );
        "sent"
    } else {
        return Err(feedback_error("not_found"));
    };
    payload["feedbackStatus"] = json!(next);
    db.update_turn_item(thread_id, turn_item_id, &payload, "completed")
        .map_err(|_| feedback_error("record_failed"))?;
    Ok(())
}

fn pasted_secret_path(t3_home: &Path, thread_id: &str, key: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(thread_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(b"pasted\0composer\0");
    hasher.update(key.as_bytes());
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    t3_home
        .join("userdata")
        .join("secrets")
        .join("files")
        .join(format!("secret-pasted-{}", &hex[..32]))
}

/// `secrets.storePasted` (T3 Code v0.1.17), matching Ferrum `secret_requests::Store::save_pasted`.
pub fn store_pasted(state: &AppState, input: &Value) -> Result<Value, Value> {
    let thread_id = input["threadId"].as_str().unwrap_or_default().trim();
    let value = input["value"].as_str().unwrap_or_default().trim();
    if thread_id.is_empty() || value.is_empty() || value.encode_utf16().count() > 4096 {
        return Err(secret_error("invalid_value"));
    }
    let key = uuid::Uuid::new_v4().to_string();
    let file = pasted_secret_path(&state.t3_home, thread_id, &key);
    let Some(parent) = file.parent() else {
        return Err(secret_error("store_failed"));
    };
    std::fs::create_dir_all(parent).map_err(|_| secret_error("store_failed"))?;
    if !file.exists() {
        std::fs::write(&file, value).map_err(|_| secret_error("store_failed"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(json!({ "file": file.to_string_lossy() }))
}

fn secret_error(reason: &str) -> Value {
    json!({ "_tag": "SecretRequestError", "reason": reason })
}

fn feedback_error(reason: &str) -> Value {
    json!({ "_tag": "AgentFeedbackRequestError", "reason": reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_source_never_returns_the_secret() {
        std::env::set_var("RS3_TEST_SECRET_VALUE", "super-secret-value");
        let result = check_source(
            &json!({ "secretProviders": { "env": { "kind": "env", "label": "Env" } } }),
            &json!({ "provider": "env", "reference": "RS3_TEST_SECRET_VALUE" }),
        );
        assert_eq!(result["_tag"], "Failed");
        assert!(!result.to_string().contains("super-secret-value"));
        std::env::remove_var("RS3_TEST_SECRET_VALUE");
    }

    #[test]
    fn missing_provider_fails_without_the_value() {
        let result = check_source(
            &json!({ "secretProviders": {} }),
            &json!({ "provider": "missing", "reference": "op://vault/item/field" }),
        );
        assert_eq!(result["_tag"], "Failed");
        assert!(result.get("value").is_none());
    }

    #[test]
    fn pasted_secret_path_stays_inside_userdata_secrets() {
        let home = Path::new("C:/tmp/rs3-test-home");
        let p = pasted_secret_path(home, "thread-1", "key-1");
        assert!(p.starts_with(home.join("userdata").join("secrets").join("files")));
        let p2 = pasted_secret_path(home, "thread-1", "key-2");
        assert_ne!(p, p2);
    }
}
