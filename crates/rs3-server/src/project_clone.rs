//! Tracked project clones with progress snapshots.

use crate::auth::{iso, now_ms};
use crate::source_control::{self};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct TrackedClone {
    pub snapshot: Value,
    pub input: Value,
    pub prepared: Option<PreparedCloneMeta>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct PreparedCloneMeta {
    pub destination: String,
    pub clone_url: String,
    pub remote_url: String,
    pub repository: Value,
}

fn clamp(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        format!(
            "{}…",
            text.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

pub fn parse_clone_progress(line: &str) -> Option<(String, Option<i64>, Option<String>)> {
    let trimmed = line.trim();
    let stage = if trimmed.starts_with("remote: Enumerating objects")
        || trimmed.starts_with("remote: Counting objects")
        || trimmed.starts_with("remote: Compressing objects")
    {
        "counting"
    } else if trimmed.starts_with("Receiving objects") {
        "receiving"
    } else if trimmed.starts_with("Resolving deltas") {
        "resolving"
    } else if trimmed.starts_with("Updating files")
        || trimmed.starts_with("Checking out files")
        || trimmed.starts_with("Filtering content")
    {
        "checkout"
    } else {
        return None;
    };
    let percent = trimmed.split('%').next().and_then(|head| {
        head.rsplit(|c: char| !c.is_ascii_digit())
            .find(|s| !s.is_empty())
            .and_then(|s| s.parse::<i64>().ok())
            .map(|n| n.clamp(0, 100))
    });
    Some((stage.into(), percent, None))
}

fn list_snapshots(state: &AppState) -> Value {
    let clones = state.git.clones.lock().unwrap();
    json!(clones
        .values()
        .map(|c| c.snapshot.clone())
        .collect::<Vec<_>>())
}

fn publish(state: &AppState) {
    let _ = state.git.clone_changes.send(list_snapshots(state));
}

fn bump(snapshot: &mut Value) {
    let seq = snapshot
        .get("sequence")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    snapshot["sequence"] = json!(seq);
}

pub fn snapshots(state: &AppState) -> Value {
    list_snapshots(state)
}

pub fn start(state: &Arc<AppState>, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("projectId is required")?;
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Cloned project");
    let created_at = payload
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| iso(now_ms()));
    let prepared = source_control::prepare_clone(payload)?;
    {
        let clones = state.git.clones.lock().unwrap();
        if clones.values().any(|c| {
            c.snapshot.get("phase").and_then(Value::as_str) == Some("running")
                && (c.snapshot.get("projectId").and_then(Value::as_str) == Some(project_id)
                    || c.snapshot.get("destinationPath").and_then(Value::as_str)
                        == Some(prepared.destination.to_string_lossy().as_ref()))
        }) {
            return Err("A clone into this destination is already in progress.".into());
        }
    }
    let dest = prepared.destination.to_string_lossy().into_owned();
    let mutation = json!({
        "type": "project.create",
        "commandId": format!("project-clone-create:{project_id}"),
        "projectId": project_id,
        "title": title,
        "workspaceRoot": dest,
        "createWorkspaceRootIfMissing": true,
    });
    let (sequence, _) = state.db.mutate_project(&mutation, &created_at)?;
    if let Some(project) = state.db.project(project_id) {
        let _ = state.shell_changes.send(json!({
            "kind": "project.updated", "sequence": sequence, "project": project,
        }));
    }
    let snapshot = json!({
        "projectId": project_id,
        "remoteUrl": prepared.remote_url,
        "destinationPath": dest,
        "repository": prepared.repository,
        "phase": "running",
        "stage": "connecting",
        "percent": null,
        "detail": null,
        "stalled": false,
        "error": null,
        "startedAt": iso(now_ms()),
        "endedAt": null,
        "sequence": 1,
    });
    let cancel = Arc::new(AtomicBool::new(false));
    state.git.clones.lock().unwrap().insert(
        project_id.to_string(),
        TrackedClone {
            snapshot: snapshot.clone(),
            input: payload.clone(),
            prepared: Some(PreparedCloneMeta {
                destination: dest.clone(),
                clone_url: prepared.clone_url.clone(),
                remote_url: prepared.remote_url.clone(),
                repository: prepared.repository.clone(),
            }),
            cancel: cancel.clone(),
        },
    );
    publish(state);
    launch(
        state.clone(),
        project_id.to_string(),
        prepared,
        cancel,
        payload
            .get("subdirectory")
            .and_then(Value::as_str)
            .map(str::to_owned),
    );
    Ok(json!({
        "projectId": project_id,
        "cwd": dest,
        "remoteUrl": source_control::redact_remote_url(&snapshot["remoteUrl"].as_str().unwrap_or("")),
        "repository": snapshot.get("repository").cloned().unwrap_or(Value::Null),
    }))
}

fn launch(
    state: Arc<AppState>,
    project_id: String,
    prepared: source_control::PreparedClone,
    cancel: Arc<AtomicBool>,
    subdirectory: Option<String>,
) {
    tokio::task::spawn_blocking(move || {
        let dest = prepared.destination.clone();
        let clone_url = prepared.clone_url.clone();
        let state_progress = state.clone();
        let project_progress = project_id.clone();
        let mut last_pulse = now_ms();
        let result = source_control::clone_into_cancellable(
            &dest,
            &clone_url,
            Some(&mut |line| {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                if let Some((stage, percent, detail)) = parse_clone_progress(line) {
                    last_pulse = now_ms();
                    let mut clones = state_progress.git.clones.lock().unwrap();
                    if let Some(tracked) = clones.get_mut(&project_progress) {
                        tracked.snapshot["stage"] = json!(stage);
                        tracked.snapshot["percent"] = json!(percent);
                        tracked.snapshot["detail"] = json!(detail.map(|d| clamp(&d, 200)));
                        tracked.snapshot["stalled"] = json!(false);
                        bump(&mut tracked.snapshot);
                    }
                    drop(clones);
                    publish(&state_progress);
                }
            }),
            Some(cancel.as_ref()),
        );
        if cancel.load(Ordering::SeqCst) {
            let _ = source_control::discard_clone(&dest);
            finish(&state, &project_id, "cancelled", None);
            return;
        }
        match result {
            Ok(()) => {
                if let Some(sub) = subdirectory {
                    let nested = dest.join(sub);
                    if nested.is_dir() {
                        let mutation = json!({
                            "type": "project.update",
                            "commandId": format!("project-clone-finish:{project_id}"),
                            "projectId": project_id,
                            "workspaceRoot": nested.to_string_lossy(),
                        });
                        let _ = state.db.mutate_project(&mutation, &iso(now_ms()));
                    }
                }
                finish(&state, &project_id, "done", None);
                let _ = state.vcs_refresh.send(());
            }
            Err(err) => finish(&state, &project_id, "failed", Some(clamp(&err, 1000))),
        }
        let _ = last_pulse;
    });
}

fn finish(state: &AppState, project_id: &str, phase: &str, error: Option<String>) {
    {
        let mut clones = state.git.clones.lock().unwrap();
        if let Some(tracked) = clones.get_mut(project_id) {
            tracked.snapshot["phase"] = json!(phase);
            tracked.snapshot["endedAt"] = json!(iso(now_ms()));
            tracked.snapshot["error"] = json!(error);
            tracked.snapshot["stalled"] = json!(false);
            bump(&mut tracked.snapshot);
        }
    }
    publish(state);
    if phase == "done" {
        let state_clone_id = project_id.to_string();
        let clones_ptr = state as *const AppState;
        // Retention is handled by leaving the snapshot until a later start supersedes it.
        let _ = (state_clone_id, clones_ptr);
    }
}

pub fn cancel(state: &AppState, project_id: &str) -> bool {
    let clones = state.git.clones.lock().unwrap();
    let Some(tracked) = clones.get(project_id) else {
        return false;
    };
    if tracked.snapshot.get("phase").and_then(Value::as_str) != Some("running") {
        return false;
    }
    tracked.cancel.store(true, Ordering::SeqCst);
    true
}

pub fn retry(state: &Arc<AppState>, project_id: &str) -> Result<bool, String> {
    let (input, dest) = {
        let clones = state.git.clones.lock().unwrap();
        let Some(tracked) = clones.get(project_id) else {
            return Ok(false);
        };
        let phase = tracked
            .snapshot
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("");
        if phase != "failed" && phase != "cancelled" {
            return Ok(false);
        }
        (
            tracked.input.clone(),
            tracked
                .prepared
                .as_ref()
                .map(|p| p.destination.clone())
                .unwrap_or_default(),
        )
    };
    if !dest.is_empty() {
        source_control::discard_clone(std::path::Path::new(&dest))?;
    }
    start(state, &input)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_receiving_progress() {
        let parsed = parse_clone_progress("Receiving objects:  42% (21/50)").unwrap();
        assert_eq!(parsed.0, "receiving");
        assert_eq!(parsed.1, Some(42));
    }
}
