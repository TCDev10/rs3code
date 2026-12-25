use crate::codex_store::field;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) fn turn_input(root: &Path, thread: &str, message: &Value) -> Result<Vec<Value>, String> {
    let mut text = field(message, "text").to_owned();
    let mut images = Vec::new();
    let mut ids = HashSet::new();
    let attachments = message["attachments"].as_array();
    if attachments.is_some_and(|v| v.len() > 100) {
        return Err("Too many Codex attachments".into());
    }
    let mut image_bytes = 0;
    for attachment in attachments.into_iter().flatten() {
        let id = field(attachment, "id");
        if !ids.insert(id) {
            return Err("Duplicate Codex attachment".into());
        }
        let path = attachment_path(root, thread, attachment)?;
        let mime = field(attachment, "mimeType").to_ascii_lowercase();
        let native_image = matches!(
            mime.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        );
        if field(attachment, "type") == "image" || native_image {
            let bytes = std::fs::metadata(&path)
                .map_err(|_| "Codex attachment is unavailable")?
                .len();
            if bytes > 10 * 1024 * 1024 {
                return Err("A Codex image exceeds the upload limit".into());
            }
            image_bytes += bytes;
            if image_bytes > 80 * 1024 * 1024 {
                return Err("Codex images exceed the total upload limit".into());
            }
        }
        let extracted = PathBuf::from(format!("{}.txt", path.display()));
        let note = if extracted.is_file() {
            format!(
                "[Attached {} \"{}\" is saved at: {} (text extracted to: {})]",
                field(attachment, "type"),
                field(attachment, "name"),
                path.display(),
                extracted.display()
            )
        } else {
            format!(
                "[Attached {} \"{}\" is saved at: {}]",
                field(attachment, "type"),
                field(attachment, "name"),
                path.display()
            )
        };
        text = if text.is_empty() {
            note
        } else {
            format!("{text}\n\n{note}")
        };
        if native_image {
            images.push(json!({"type":"localImage","path":path}));
        }
    }
    let mut input = Vec::new();
    if !text.trim().is_empty() {
        input.push(json!({"type":"text","text":text,"text_elements":[]}));
    }
    input.extend(images);
    if input.is_empty() {
        return Err("A Codex message requires text or an attachment".into());
    }
    Ok(input)
}

fn is_active_run(status: &str) -> bool {
    matches!(status, "preparing" | "starting" | "running" | "waiting")
}

fn is_slash_command(message: &Value) -> bool {
    if message["attachments"]
        .as_array()
        .is_some_and(|attachments| !attachments.is_empty())
    {
        return false;
    }
    let text = field(message, "text").trim();
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || matches!(first, '_' | ':' | '-')) {
        return false;
    }
    for c in chars {
        if c.is_whitespace() {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-')) {
            return false;
        }
    }
    true
}

fn is_maintenance(message: &Value) -> bool {
    message["attachments"]
        .as_array()
        .is_none_or(|attachments| attachments.is_empty())
        && matches!(
            field(message, "text").trim().to_ascii_lowercase().as_str(),
            "/compact" | "/logout"
        )
}

fn session_turns<'a>(
    run: &Value,
    threads: Option<&'a Vec<Value>>,
    sessions: Option<&'a Vec<Value>>,
) -> Option<&'a Value> {
    let provider_thread = threads?
        .iter()
        .find(|thread| thread["id"] == run["providerThreadId"])?;
    sessions?
        .iter()
        .find(|session| session["id"] == provider_thread["providerSessionId"])
        .map(|session| &session["capabilities"]["turns"])
}

/// Resolves the client `deliveryIntent` onto the dispatch mode Codex should execute.
pub(super) fn resolve_dispatch_mode(
    cmd: &Value,
    projection: Option<&Value>,
    live_run: Option<&str>,
    stopping: bool,
) -> Value {
    let requested = cmd
        .get("dispatchMode")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"type":"start_immediately"}));
    let intent = cmd["deliveryIntent"]
        .as_str()
        .filter(|value| matches!(*value, "auto" | "steer" | "restart"));
    let runs = projection.and_then(|value| value["runs"].as_array());
    let turns = projection.and_then(|value| value["providerTurns"].as_array());
    let messages = projection.and_then(|value| value["messages"].as_array());
    let sessions = projection.and_then(|value| value["providerSessions"].as_array());
    let threads = projection.and_then(|value| value["providerThreads"].as_array());
    let active = runs
        .into_iter()
        .flatten()
        .rev()
        .find(|run| is_active_run(field(run, "status")));

    let mut mode = match intent {
        None => requested,
        Some(_) if active.is_none() => json!({"type":"start_immediately"}),
        Some("steer") => json!({"type":"steer_active","targetRunId":active.unwrap()["id"]}),
        Some("restart") => json!({"type":"restart_active","targetRunId":active.unwrap()["id"]}),
        Some(_) => {
            let run = active.unwrap();
            let running_turn = live_run == run["id"].as_str()
                && !stopping
                && !matches!(field(run, "status"), "preparing" | "starting")
                && turns.into_iter().flatten().any(|turn| {
                    turn["runAttemptId"] == run["activeAttemptId"] && turn["status"] == "running"
                });
            if !running_turn {
                json!({"type":"queue_after_active"})
            } else {
                let caps = session_turns(run, threads, sessions);
                if caps.and_then(|turns| turns["supportsActiveSteering"].as_bool()) != Some(false) {
                    json!({"type":"steer_active","targetRunId":run["id"]})
                } else if caps.and_then(|turns| turns["supportsQueuedMessages"].as_bool())
                    != Some(false)
                {
                    json!({"type":"queue_after_active"})
                } else if caps
                    .is_some_and(|turns| turns["supportsSteeringByInterruptRestart"] == true)
                {
                    json!({"type":"restart_active","targetRunId":run["id"]})
                } else {
                    json!({"type":"queue_after_active"})
                }
            }
        }
    };

    if mode["type"] == "steer_active" {
        let target = runs
            .into_iter()
            .flatten()
            .find(|run| run["id"] == mode["targetRunId"]);
        let target_message = target.and_then(|run| {
            messages
                .into_iter()
                .flatten()
                .find(|message| message["id"] == run["userMessageId"])
        });
        if is_slash_command(cmd) || target_message.is_some_and(is_maintenance) {
            mode = json!({"type":"queue_after_active"});
        }
    }
    if (cmd["freshContext"] == true || cmd.get("outputSchema").is_some_and(Value::is_object))
        && matches!(
            mode["type"].as_str(),
            Some("steer_active" | "restart_active")
        )
    {
        mode = json!({"type":"queue_after_active"});
    }
    if matches!(
        mode["type"].as_str(),
        Some("steer_active" | "restart_active")
    ) {
        if let Some(target) = runs
            .into_iter()
            .flatten()
            .find(|run| run["id"] == mode["targetRunId"])
        {
            let status = field(target, "status");
            let turn = turns
                .into_iter()
                .flatten()
                .filter(|turn| turn["nodeId"] == target["rootNodeId"])
                .last();
            let late = status == "completed"
                || (mode["type"] == "restart_active" && !is_active_run(status))
                || (matches!(status, "running" | "waiting")
                    && turn.is_some_and(|turn| {
                        turn["status"] == "completed"
                            || (mode["type"] == "restart_active"
                                && !matches!(field(turn, "status"), "pending" | "running"))
                    }));
            if late {
                mode = json!({"type":"start_immediately"});
            }
        }
    }
    if mode["type"] == "steer_active" && live_run != mode["targetRunId"].as_str() {
        mode = json!({"type":"queue_after_active"});
    }
    mode
}

pub(super) fn claim_attachments(
    root: &Path,
    thread: &str,
    message: &mut Value,
) -> Result<(), String> {
    turn_input(root, thread, message)?;
    let owner = thread_segment(thread);
    for attachment in message["attachments"].as_array_mut().into_iter().flatten() {
        let Some(suffix) = field(attachment, "id").strip_prefix("pending-") else {
            continue;
        };
        let source = attachment_path(root, thread, attachment)?;
        let final_id = format!("{owner}-{suffix}");
        let target = source.with_file_name(format!(
            "{final_id}.{}",
            source.extension().unwrap_or_default().to_string_lossy()
        ));
        let mut input =
            std::fs::File::open(&source).map_err(|_| "Codex attachment cannot be opened")?;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(mut output) => {
                if std::io::copy(&mut input, &mut output).is_err() {
                    drop(output);
                    let _ = std::fs::remove_file(&target);
                    return Err("Codex attachment could not be claimed".into());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("Codex attachment could not be claimed".into()),
        }
        attachment["id"] = json!(final_id);
        attachment_path(root, thread, attachment)?;
    }
    Ok(())
}

fn attachment_path(base: &Path, thread: &str, attachment: &Value) -> Result<PathBuf, String> {
    let id = field(attachment, "id");
    if id.len() > 130
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("Invalid Codex attachment id".into());
    }
    let owner = thread_segment(thread);
    let valid_suffix = |suffix: &str| {
        let Some(uuid) = suffix.get(..36) else {
            return false;
        };
        uuid::Uuid::parse_str(uuid).is_ok()
            && suffix.get(36..).is_some_and(|ext| {
                ext.is_empty()
                    || ext.strip_prefix('-').is_some_and(|ext| {
                        !ext.is_empty()
                            && ext.len() <= 10
                            && ext.bytes().all(|c| c.is_ascii_alphanumeric())
                    })
            })
    };
    let owns = id
        .strip_prefix(&format!("{owner}-"))
        .is_some_and(valid_suffix);
    let pending = id.strip_prefix("pending-").is_some_and(valid_suffix);
    if owner.is_empty() || (!owns && !pending) {
        return Err("Codex attachment does not belong to this thread".into());
    }
    let mime = field(attachment, "mimeType").to_ascii_lowercase();
    let extension = match field(attachment, "type") {
        "image" => match mime.as_str() {
            "image/png" => "png",
            "image/jpeg" | "image/jpg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/svg+xml" => "svg",
            "image/avif" => "avif",
            "image/bmp" => "bmp",
            "image/tiff" => "tiff",
            "image/heic" => "heic",
            "image/heif" => "heif",
            "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
            _ => return Err("Unsupported Codex image attachment type".into()),
        },
        "file" => Path::new(field(attachment, "name"))
            .extension()
            .and_then(|v| v.to_str())
            .filter(|ext| {
                !ext.is_empty()
                    && ext.len() <= 10
                    && !ext.eq_ignore_ascii_case("part")
                    && ext.bytes().all(|c| c.is_ascii_alphanumeric())
            })
            .unwrap_or("bin"),
        _ => return Err("Unsupported Codex attachment type".into()),
    }
    .to_ascii_lowercase();
    let root = base
        .join("userdata")
        .join("attachments")
        .canonicalize()
        .map_err(|_| "Codex attachment storage is unavailable")?;
    let path = root.join(format!("{id}.{extension}"));
    let meta = std::fs::symlink_metadata(&path).map_err(|_| "Codex attachment was not found")?;
    let expected = attachment
        .get("fullSizeBytes")
        .unwrap_or(&attachment["sizeBytes"])
        .as_u64();
    if !meta.is_file() || expected != Some(meta.len()) {
        return Err("Codex attachment size or type does not match the stored upload".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|_| "Codex attachment was not found")?;
    if resolved.parent() != Some(root.as_path()) {
        return Err("Codex attachment is outside attachment storage".into());
    }
    Ok(resolved)
}

fn thread_segment(thread: &str) -> String {
    let mut result = String::new();
    for c in thread.trim().bytes() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == b'_' {
            result.push(c as char);
        } else if !result.ends_with('-') {
            result.push('-');
        }
    }
    let segment = result
        .trim_matches(['-', '_'])
        .chars()
        .take(80)
        .collect::<String>();
    let segment = segment.trim_end_matches(['-', '_']);
    if segment == "pending" {
        "_pending".into()
    } else {
        segment.into()
    }
}

fn runtime_policy(thread: &Value) -> (Value, &'static str, Value) {
    match field(thread, "runtimeMode") {
        "auto-accept-edits" => (
            json!("on-request"),
            "user",
            json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false}),
        ),
        "auto" => (
            json!("on-request"),
            "auto_review",
            json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false}),
        ),
        "full-access" => (
            json!({"granular":{"mcp_elicitations":true,"request_permissions":false,"rules":false,"sandbox_approval":false,"skill_approval":false}}),
            "user",
            json!({"type":"dangerFullAccess"}),
        ),
        _ => (
            json!("untrusted"),
            "user",
            json!({"type":"readOnly","networkAccess":false}),
        ),
    }
}

fn effort(selection: &Value) -> Option<&str> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| matches!(field(option, "id"), "reasoningEffort" | "thinking"))?["value"]
        .as_str()
        .filter(|value| {
            matches!(
                *value,
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
        })
}

pub(super) fn load_params(thread: &Value, run: &Value, cwd: &str, native: Option<&str>) -> Value {
    let (approval, reviewer, sandbox) = runtime_policy(thread);
    // A resumed native goal may run before turn/start applies the turn's settings.
    let load_sandbox = if sandbox["type"] == "dangerFullAccess" {
        "danger-full-access"
    } else {
        "read-only"
    };
    let mut params = json!({"cwd":cwd,"approvalPolicy":approval,"approvalsReviewer":reviewer,"sandbox":load_sandbox,
        "config":{"tools.update_plan.enabled":true,"shell_environment_policy.set.T3CODE_THREAD_ID":thread["id"]}});
    if let Some(native) = native {
        params["threadId"] = json!(native);
        params["excludeTurns"] = json!(true);
    }
    let selection = &run["modelSelection"];
    if let Some(model) = model(selection) {
        params["model"] = json!(model);
    }
    if let Some(effort) = effort(selection) {
        params["config"]["model_reasoning_effort"] = json!(effort);
    }
    params
}

pub(super) fn service_tier(selection: &Value) -> Option<&str> {
    let options = selection["options"].as_array().into_iter().flatten();
    if let Some(value) = options
        .clone()
        .find(|option| field(option, "id") == "serviceTier")
        .and_then(|option| option["value"].as_str())
    {
        return Some(value);
    }
    if options
        .clone()
        .find(|option| field(option, "id") == "fastMode")
        .and_then(|option| option["value"].as_bool())
        == Some(true)
    {
        return Some("fast");
    }
    None
}

pub(super) fn turn_params(
    thread: &Value,
    run: &Value,
    cwd: &str,
    native: &str,
    input: Vec<Value>,
) -> Value {
    let (approval, reviewer, sandbox) = runtime_policy(thread);
    let selection = &run["modelSelection"];
    let mut params = json!({"threadId":native,"input":input,"cwd":cwd,"approvalPolicy":approval,
        "approvalsReviewer":reviewer,"sandboxPolicy":sandbox,"summary":"auto",
        "clientUserMessageId":run["userMessageId"]});
    let model = model(selection);
    if let Some(model) = model {
        params["model"] = json!(model);
    }
    let service_tier = service_tier(selection);
    if let Some(tier) = service_tier.filter(|tier| !tier.is_empty() && *tier != "default") {
        params["serviceTier"] = json!(tier);
    }
    if let Some(effort) = effort(selection) {
        params["effort"] = json!(effort);
    }
    if let Some(model) = model {
        params["collaborationMode"] = json!({
            "mode":if field(thread,"interactionMode")=="plan" {"plan"} else {"default"},
            "settings":{"model":model}
        });
        if let Some(value) = params.get("effort").cloned() {
            params["collaborationMode"]["settings"]["reasoning_effort"] = value;
        }
    }
    if let Some(schema) = run.get("outputSchema").filter(|v| v.is_object()) {
        params["outputSchema"] = schema.clone();
    }
    params
}

pub(super) fn model(selection: &Value) -> Option<&str> {
    selection["model"]
        .as_str()
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("default"))
}
