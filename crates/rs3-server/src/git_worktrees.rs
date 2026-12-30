//! Managed git worktrees and the worktree-setup progress tracker.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use crate::vcs;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::oneshot;

const STAGE_ORDER: [&str; 5] = ["fetch", "checkout", "submodules", "setup-script", "agent"];

pub struct TrackedSetup {
    pub snapshot: Value,
    pub cancel: Option<oneshot::Sender<()>>,
    /// Set when worktreeSetup.cancel stops a launch preparation, which has no setup fiber.
    pub launch_cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

fn worktrees_root(state: &AppState) -> PathBuf {
    let settings = state.settings.current();
    let configured = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !configured.is_empty() {
        let expanded = if let Some(rest) = configured.strip_prefix("~/") {
            home_dir().join(rest)
        } else {
            PathBuf::from(configured)
        };
        if expanded.is_absolute() {
            return expanded;
        }
    }
    state.t3_home.join("worktrees")
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn managed_path(state: &AppState, cwd: &str, branch: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let repo_name = Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let mut hasher = Sha256::new();
    hasher.update(cwd.as_bytes());
    hasher.update(b"\0");
    hasher.update(branch.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    let mut prefix = String::new();
    for ch in branch.replace('/', "-").chars() {
        if prefix.len() + ch.len_utf8() > 23 {
            break;
        }
        prefix.push(ch);
    }
    let mut path = worktrees_root(state)
        .join(&repo_name)
        .join(format!("{prefix}-{}", &hash[..16]));
    let mut n = 2;
    while path.exists() {
        path = worktrees_root(state)
            .join(&repo_name)
            .join(format!("{prefix}-{}-{n}", &hash[..16]));
        n += 1;
    }
    path
}

pub fn create_worktree(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let ref_name = payload.get("refName").and_then(Value::as_str).unwrap_or("");
    if cwd.is_empty() || ref_name.is_empty() {
        return Err("cwd and refName are required".into());
    }
    if !vcs::is_repo(cwd) {
        return Err(vcs::git_command_error(
            "vcs.createWorktree",
            "git worktree add",
            cwd,
            "not a git repository",
        ));
    }
    let prefix = vcs::run_git(cwd, &["rev-parse", "--show-prefix"]);
    if prefix.ok
        && !prefix.stdout.is_empty()
        && !vcs::run_git(cwd, &["rev-parse", "--verify", "--quiet", "HEAD:./"]).ok
    {
        return Err(vcs::git_command_error(
            "vcs.createWorktree",
            "git worktree add",
            cwd,
            "Worktrees can only be created from the repository root.",
        ));
    }
    let new_ref = payload
        .get("newRefName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let checkout_ref = if let Some(new_ref) = new_ref {
        let created = vcs::run_git(cwd, &["branch", "--no-track", "--", new_ref, ref_name]);
        if !created.ok {
            return Err(vcs::git_command_error(
                "vcs.createWorktree",
                "git branch",
                cwd,
                &created.stderr,
            ));
        }
        new_ref.to_string()
    } else {
        ref_name.to_string()
    };
    let path = match payload.get("path").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => {
            let raw = PathBuf::from(p);
            if raw.is_absolute() {
                raw
            } else {
                Path::new(cwd).join(raw)
            }
        }
        _ => managed_path(state, cwd, &checkout_ref),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create worktree parent: {e}"))?;
    }
    let path_str = path.to_string_lossy().into_owned();
    let out = vcs::run_git(cwd, &["worktree", "add", "--", &path_str, &checkout_ref]);
    if !out.ok {
        return Err(vcs::git_command_error(
            "vcs.createWorktree",
            "git worktree add",
            cwd,
            &out.stderr,
        ));
    }
    let _ = vcs::run_git(&path_str, &["submodule", "update", "--init", "--recursive"]);
    Ok(json!({ "worktree": { "path": path_str, "refName": checkout_ref } }))
}

pub fn remove_worktree(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let force = payload.get("force").and_then(Value::as_bool) == Some(true);
    if cwd.is_empty() || path.is_empty() {
        return Err("cwd and path are required".into());
    }
    let target = {
        let raw = PathBuf::from(path);
        if raw.is_absolute() {
            raw
        } else {
            Path::new(cwd).join(raw)
        }
    };
    let target_str = target.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push("--");
    args.push(&target_str);
    let out = vcs::run_git(cwd, &args);
    if !out.ok {
        if !target.exists() {
            let _ = vcs::run_git(cwd, &["worktree", "prune"]);
            return Ok(Value::Null);
        }
        return Err(vcs::git_command_error(
            "vcs.removeWorktree",
            "git worktree remove",
            cwd,
            &out.stderr,
        ));
    }
    Ok(Value::Null)
}

fn empty_stage(id: &str) -> Value {
    json!({
        "id": id,
        "status": "pending",
        "startedAt": null,
        "endedAt": null,
        "percent": null,
        "detail": null,
        "tail": [],
    })
}

fn publish_setup(state: &AppState, thread_id: &str, snapshot: Value) {
    let _ = state
        .git
        .setup_changes
        .send((thread_id.to_string(), snapshot));
}

pub fn setup_snapshot(state: &AppState, thread_id: &str) -> Value {
    state
        .git
        .setups
        .lock()
        .unwrap()
        .get(thread_id)
        .map(|t| t.snapshot.clone())
        .unwrap_or(Value::Null)
}

pub fn cancel_setup(state: &AppState, thread_id: &str) -> bool {
    let mut setups = state.git.setups.lock().unwrap();
    let Some(tracked) = setups.get_mut(thread_id) else {
        return false;
    };
    if tracked.snapshot.get("phase").and_then(Value::as_str) != Some("running") {
        return false;
    }
    if let Some(tx) = tracked.cancel.take() {
        let _ = tx.send(());
        true
    } else if let Some(flag) = tracked.launch_cancelled.as_ref() {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        true
    } else {
        false
    }
}

fn update_stage(snapshot: &mut Value, id: &str, status: &str, detail: Option<&str>) {
    let now = iso(now_ms());
    if let Some(stages) = snapshot.get_mut("stages").and_then(Value::as_array_mut) {
        for stage in stages {
            if stage.get("id").and_then(Value::as_str) == Some(id) {
                if status == "running" && stage.get("startedAt").map(Value::is_null).unwrap_or(true)
                {
                    stage["startedAt"] = json!(now);
                }
                if matches!(status, "done" | "skipped" | "warning" | "failed") {
                    stage["endedAt"] = json!(now);
                }
                stage["status"] = json!(status);
                if let Some(detail) = detail {
                    stage["detail"] = json!(detail.chars().take(200).collect::<String>());
                }
            }
        }
    }
    let seq = snapshot
        .get("sequence")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    snapshot["sequence"] = json!(seq);
}

fn bump(snapshot: &mut Value) {
    let seq = snapshot
        .get("sequence")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    snapshot["sequence"] = json!(seq);
}

/// Records that a launch started preparing its worktree, for subscribeWorktreeSetup.
pub(crate) fn track_launch_setup(state: &AppState, thread_id: &str, strategy: &Value) {
    if strategy.get("type").and_then(Value::as_str) != Some("worktree") {
        return;
    }
    let snapshot = json!({
        "threadId": thread_id,
        "phase": "running",
        "startedAt": iso(now_ms()),
        "endedAt": null,
        "branch": strategy.get("branch").cloned().unwrap_or(Value::Null),
        "baseRef": strategy.get("baseRef").and_then(Value::as_str).unwrap_or("HEAD"),
        "worktreePath": null,
        "setupScript": null,
        "stages": STAGE_ORDER.iter().map(|id| empty_stage(id)).collect::<Vec<_>>(),
        "error": null,
        "sequence": 1,
        "attemptId": uuid::Uuid::new_v4().to_string(),
    });
    state.git.setups.lock().unwrap().insert(
        thread_id.to_string(),
        TrackedSetup {
            snapshot: snapshot.clone(),
            cancel: None,
            launch_cancelled: Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            ))),
        },
    );
    publish_setup(state, thread_id, snapshot);
}

pub(crate) fn launch_setup_cancelled(state: &AppState, thread_id: &str) -> bool {
    state
        .git
        .setups
        .lock()
        .unwrap()
        .get(thread_id)
        .and_then(|tracked| tracked.launch_cancelled.as_ref())
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
}

pub(crate) fn track_launch_tail(state: &AppState, thread_id: &str, line: &str) {
    let mut setups = state.git.setups.lock().unwrap();
    let Some(tracked) = setups.get_mut(thread_id) else {
        return;
    };
    if tracked.snapshot["phase"] != "running" {
        return;
    }
    if let Some(stages) = tracked
        .snapshot
        .get_mut("stages")
        .and_then(Value::as_array_mut)
    {
        for stage in stages {
            if stage.get("id").and_then(Value::as_str) == Some("setup-script") {
                let mut tail = stage
                    .get("tail")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                tail.push(json!(line.chars().take(400).collect::<String>()));
                if tail.len() > 4 {
                    tail.drain(..tail.len() - 4);
                }
                stage["tail"] = json!(tail);
            }
        }
    }
    bump(&mut tracked.snapshot);
    publish_setup(state, thread_id, tracked.snapshot.clone());
}

pub(crate) fn track_launch_script(state: &AppState, thread_id: &str, script: Value) {
    let mut setups = state.git.setups.lock().unwrap();
    let Some(tracked) = setups.get_mut(thread_id) else {
        return;
    };
    if tracked.snapshot["phase"] != "running" {
        return;
    }
    tracked.snapshot["setupScript"] = script;
    bump(&mut tracked.snapshot);
    publish_setup(state, thread_id, tracked.snapshot.clone());
}

pub(crate) fn track_launch_stage(
    state: &AppState,
    thread_id: &str,
    stage: &str,
    status: &str,
    detail: Option<&str>,
) {
    let mut setups = state.git.setups.lock().unwrap();
    let Some(tracked) = setups.get_mut(thread_id) else {
        return;
    };
    if tracked.snapshot["phase"] != "running" {
        return;
    }
    update_stage(&mut tracked.snapshot, stage, status, detail);
    bump(&mut tracked.snapshot);
    publish_setup(state, thread_id, tracked.snapshot.clone());
}

pub(crate) fn track_launch_finish(
    state: &AppState,
    thread_id: &str,
    phase: &str,
    error: Option<&str>,
    path: Option<&str>,
) {
    let mut setups = state.git.setups.lock().unwrap();
    let Some(tracked) = setups.get_mut(thread_id) else {
        return;
    };
    if tracked.snapshot["phase"] != "running" {
        return;
    }
    tracked.snapshot["phase"] = json!(phase);
    tracked.snapshot["endedAt"] = json!(iso(now_ms()));
    tracked.snapshot["error"] = json!(error);
    if let Some(path) = path {
        tracked.snapshot["worktreePath"] = json!(path);
    }
    tracked.cancel = None;
    bump(&mut tracked.snapshot);
    publish_setup(state, thread_id, tracked.snapshot.clone());
}

/// Starts worktree setup for a newly launched worktree thread.
pub fn begin_setup_for_launch(state: &Arc<AppState>, thread_id: &str, cwd: &str, strategy: &Value) {
    if strategy.get("type").and_then(Value::as_str) != Some("worktree") {
        return;
    }
    let base_ref = strategy
        .get("baseRef")
        .and_then(Value::as_str)
        .unwrap_or("HEAD")
        .to_string();
    let branch = strategy
        .get("branch")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("t3code/{}", &thread_id[..thread_id.len().min(8)]));
    // Launch already prepared the worktree before the thread row; reuse that path
    // so setup tracking does not create a second checkout.
    let existing_path = state
        .db
        .thread_payload(thread_id)
        .and_then(|thread| {
            thread
                .get("worktreePath")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|path| !path.is_empty() && Path::new(path).is_dir());
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let started = iso(now_ms());
    let snapshot = json!({
        "threadId": thread_id,
        "phase": "running",
        "startedAt": started,
        "endedAt": null,
        "branch": branch,
        "baseRef": base_ref,
        "worktreePath": existing_path,
        "setupScript": null,
        "stages": STAGE_ORDER.iter().map(|id| empty_stage(id)).collect::<Vec<_>>(),
        "error": null,
        "sequence": 1,
        "attemptId": uuid::Uuid::new_v4().to_string(),
    });
    state.git.setups.lock().unwrap().insert(
        thread_id.to_string(),
        TrackedSetup {
            snapshot: snapshot.clone(),
            cancel: Some(cancel_tx),
            launch_cancelled: None,
        },
    );
    publish_setup(state, thread_id, snapshot);

    let state2 = state.clone();
    let thread_id = thread_id.to_string();
    let cwd = cwd.to_string();
    tokio::spawn(async move {
        let finish = |phase: &str, error: Option<String>, path: Option<String>| {
            let mut setups = state2.git.setups.lock().unwrap();
            if let Some(tracked) = setups.get_mut(&thread_id) {
                tracked.snapshot["phase"] = json!(phase);
                tracked.snapshot["endedAt"] = json!(iso(now_ms()));
                tracked.snapshot["error"] = json!(error);
                if let Some(path) = path {
                    tracked.snapshot["worktreePath"] = json!(path);
                }
                tracked.cancel = None;
                let seq = tracked
                    .snapshot
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + 1;
                tracked.snapshot["sequence"] = json!(seq);
                publish_setup(&state2, &thread_id, tracked.snapshot.clone());
            }
        };
        let set_stage = |id: &str, status: &str, detail: Option<&str>| {
            let mut setups = state2.git.setups.lock().unwrap();
            if let Some(tracked) = setups.get_mut(&thread_id) {
                update_stage(&mut tracked.snapshot, id, status, detail);
                publish_setup(&state2, &thread_id, tracked.snapshot.clone());
            }
        };

        tokio::select! {
            _ = &mut cancel_rx => {
                finish("cancelled", None, None);
                return;
            }
            _ = async {
                let path = if let Some(path) = existing_path {
                    set_stage("fetch", "done", None);
                    set_stage("checkout", "done", None);
                    path
                } else {
                    set_stage("fetch", "running", Some("Fetching base branch"));
                    if vcs::is_repo(&cwd) {
                        let _ = vcs::run_git(&cwd, &["fetch", "--no-tags", "--", "origin", &base_ref]);
                    }
                    set_stage("fetch", "done", None);
                    set_stage("checkout", "running", Some("Creating worktree"));
                    match create_worktree(&state2, &json!({
                        "cwd": cwd,
                        "refName": base_ref,
                        "newRefName": branch,
                        "path": null,
                    })) {
                        Ok(created) => {
                            let path = created.pointer("/worktree/path").and_then(Value::as_str).unwrap_or("").to_string();
                            {
                                let mut setups = state2.git.setups.lock().unwrap();
                                if let Some(tracked) = setups.get_mut(&thread_id) {
                                    tracked.snapshot["worktreePath"] = json!(path);
                                }
                            }
                            set_stage("checkout", "done", None);
                            path
                        }
                        Err(err) => {
                            set_stage("checkout", "failed", Some(&err));
                            finish("failed", Some(err), None);
                            return;
                        }
                    }
                };
                set_stage("submodules", "running", None);
                if !path.is_empty() {
                    let sub = vcs::run_git(&path, &["submodule", "update", "--init", "--recursive"]);
                    set_stage("submodules", if sub.ok { "done" } else { "warning" }, None);
                } else {
                    set_stage("submodules", "skipped", None);
                }
                set_stage("setup-script", "skipped", None);
                set_stage("agent", "done", None);
                finish("done", None, Some(path));
            } => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::run_git;
    use std::fs;

    #[test]
    fn create_and_remove_worktree() {
        let dir = std::env::temp_dir().join(format!("rs3-wt-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_str().unwrap();
        assert!(run_git(cwd, &["init"]).ok);
        assert!(run_git(cwd, &["config", "user.email", "test@example.com"]).ok);
        assert!(run_git(cwd, &["config", "user.name", "Test"]).ok);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        assert!(run_git(cwd, &["add", "README.md"]).ok);
        assert!(run_git(cwd, &["commit", "-m", "init"]).ok);
        let branch = vcs::current_branch(cwd).unwrap();
        let dest = dir.join("linked");
        let created = create_worktree(
            &dummy_state(),
            &json!({ "cwd": cwd, "refName": branch, "newRefName": "wt-branch", "path": dest.to_str().unwrap() }),
        )
        .unwrap();
        assert!(Path::new(created["worktree"]["path"].as_str().unwrap()).is_dir());
        remove_worktree(&json!({ "cwd": cwd, "path": dest.to_str().unwrap(), "force": true }))
            .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    fn dummy_state() -> AppState {
        // create_worktree only reads settings/t3_home when path is null.
        let home = std::env::temp_dir().join(format!("rs3-home-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let db = crate::db::Database::open(&home).unwrap();
        let auth = crate::auth::Auth::load(&home, None).unwrap();
        let settings = crate::settings::SettingsStore::load(&home).unwrap();
        AppState::new(
            crate::bootstrap::Bootstrap::from_env(),
            home,
            db,
            auth,
            settings,
            None,
        )
    }
}
