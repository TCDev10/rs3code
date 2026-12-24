//! Thread handoff to a linked environment.

use crate::integrations::{fail_tagged, now_iso, save_thread_payload, RpcError};
use crate::peer_links;
use crate::state::AppState;
use serde_json::{json, Value};

const STILL_FENCED: &str =
    "This thread arrived over a limited link. Adopt it here before moving it on.";

fn handoff_error(reason: &str, message: impl Into<String>) -> RpcError {
    fail_tagged(
        "ThreadHandoffError",
        json!({ "reason": reason, "message": message.into() }),
    )
}

fn thread_of(state: &AppState, thread_id: &str) -> Result<Value, RpcError> {
    state
        .db
        .thread_payload(thread_id)
        .ok_or_else(|| handoff_error("not_found", "The thread was not found."))
}

fn is_fenced(thread: &Value) -> bool {
    let Some(origin) = thread.get("linkOrigin") else {
        return false;
    };
    origin.get("adopted").and_then(Value::as_bool) != Some(true)
        && origin.get("access").and_then(Value::as_str) != Some("full-access")
}

const MAX_HANDOFF_BUNDLE_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_CONTINUATION: &str =
    "This thread was just moved here from another machine, with its conversation and its uncommitted work. Continue where it left off.";

struct PackedCheckout {
    bundle_path: std::path::PathBuf,
    bundle_bytes: u64,
    branch: Option<String>,
    tip: String,
    snapshot: String,
}

fn git_env() -> [(&'static str, &'static str); 4] {
    [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("GCM_INTERACTIVE", "never"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
    ]
}

fn git_cmd(cwd: &str, args: &[&str]) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    for (key, value) in git_env() {
        cmd.env(key, value);
    }
    cmd
}

fn git_out(cwd: &str, args: &[&str]) -> Result<String, String> {
    let output = git_cmd(cwd, args)
        .output()
        .map_err(|_| "Git could not run.".to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_can_pack(cwd: &str) -> bool {
    git_out(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok()
}

fn pack_checkout(
    cwd: &str,
    handoff_id: &str,
    out_dir: &std::path::Path,
) -> Result<PackedCheckout, String> {
    if !git_can_pack(cwd) {
        return Err(
            "This thread's folder is not a Git repository with a commit, so it cannot move.".into(),
        );
    }
    let top = git_out(cwd, &["rev-parse", "--show-toplevel"])?;
    let tip = git_out(&top, &["rev-parse", "HEAD"])?;
    let branch = git_cmd(&top, &["symbolic-ref", "--quiet", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let name = String::from_utf8_lossy(&o.stdout).trim().to_string();
            name.strip_prefix("refs/heads/")
                .map(str::to_string)
                .or(Some(name))
        })
        .filter(|name| !name.is_empty());
    let git_dir = git_out(&top, &["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let index_path = std::path::Path::new(&git_dir).join(format!("t3-handoff-index-{handoff_id}"));
    let snapshot = (|| {
        let read_tree = git_cmd(&top, &["read-tree", &tip])
            .env("GIT_INDEX_FILE", &index_path)
            .output()
            .map_err(|_| "The working tree could not be read.".to_string())?;
        if !read_tree.status.success() {
            return Err("The working tree could not be read.".into());
        }
        let added = git_cmd(&top, &["add", "--all", "--", ":/"])
            .env("GIT_INDEX_FILE", &index_path)
            .output()
            .map_err(|_| "The working tree could not be read.".to_string())?;
        if !added.status.success() {
            return Err(String::from_utf8_lossy(&added.stderr).trim().to_string());
        }
        let tree_out = git_cmd(&top, &["write-tree"])
            .env("GIT_INDEX_FILE", &index_path)
            .output()
            .map_err(|_| "The working tree could not be written.".to_string())?;
        if !tree_out.status.success() {
            return Err("The working tree could not be written.".into());
        }
        let tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
        let commit = git_cmd(
            &top,
            &[
                "commit-tree",
                &tree,
                "-p",
                &tip,
                "-m",
                &format!("T3 Code handoff {handoff_id}"),
            ],
        )
        .env("GIT_INDEX_FILE", &index_path)
        .env("GIT_AUTHOR_NAME", "T3 Code")
        .env("GIT_AUTHOR_EMAIL", "t3code@users.noreply.github.com")
        .env("GIT_COMMITTER_NAME", "T3 Code")
        .env("GIT_COMMITTER_EMAIL", "t3code@users.noreply.github.com")
        .output()
        .map_err(|_| "The handoff snapshot could not be written.".to_string())?;
        if !commit.status.success() {
            return Err("The handoff snapshot could not be written.".into());
        }
        Ok(String::from_utf8_lossy(&commit.stdout).trim().to_string())
    })();
    let _ = std::fs::remove_file(&index_path);
    let _ = std::fs::remove_file(format!("{}.lock", index_path.display()));
    let snapshot = snapshot?;
    let snapshot_ref = format!("refs/t3/handoff/{handoff_id}/snapshot");
    git_out(&top, &["update-ref", &snapshot_ref, &snapshot])?;
    let bundle_path = out_dir.join(format!("{handoff_id}.bundle"));
    let has_origin = git_out(&top, &["remote", "get-url", "origin"]).is_ok();
    let mut args = vec![
        "bundle",
        "create",
        bundle_path.to_str().unwrap_or(""),
        &snapshot_ref,
    ];
    if has_origin {
        args.extend(["--not", "--remotes=origin"]);
    }
    let bundled = git_cmd(&top, &args).output();
    let _ = git_cmd(&top, &["update-ref", "-d", &snapshot_ref]).output();
    let bundled = bundled.map_err(|_| "The bundle was not written.".to_string())?;
    if !bundled.status.success() {
        return Err("The bundle was not written.".into());
    }
    let bundle_bytes = std::fs::metadata(&bundle_path)
        .map(|m| m.len())
        .map_err(|_| "The bundle was not written.".to_string())?;
    if bundle_bytes > MAX_HANDOFF_BUNDLE_BYTES {
        let _ = std::fs::remove_file(&bundle_path);
        return Err("The work is too large to move. Push the branch, then try again.".into());
    }
    Ok(PackedCheckout {
        bundle_path,
        bundle_bytes,
        branch,
        tip,
        snapshot,
    })
}

fn thread_cwd(state: &AppState, thread: &Value) -> Option<String> {
    if let Some(w) = thread.get("worktreePath").and_then(Value::as_str) {
        return Some(w.to_string());
    }
    thread
        .get("projectId")
        .and_then(Value::as_str)
        .and_then(|p| state.db.project_root(p))
}

fn running(state: &AppState, thread_id: &str) -> bool {
    state
        .db
        .thread_projection(thread_id)
        .and_then(|p| p.get("runs").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .any(|run| {
            matches!(
                run.get("status").and_then(Value::as_str),
                Some("running" | "starting" | "waiting" | "queued" | "preparing")
            )
        })
}

pub async fn options(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let thread = thread_of(state, thread_id)?;
    let listed = peer_links::list(state)
        .await
        .unwrap_or_else(|_| json!({ "links": [] }));
    let cwd = thread_cwd(state, &thread);
    let not_git = cwd.as_deref().map(|c| !git_can_pack(c)).unwrap_or(false);
    let mut options = Vec::new();
    for link in listed
        .get("links")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let environment_id = link.get("environmentId").cloned().unwrap_or(Value::Null);
        let label = link.get("label").cloned().unwrap_or(json!(""));
        let status = link
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unreachable");
        let access = link.get("access").and_then(Value::as_str).unwrap_or("");
        if status != "reachable" || access == "read-only" {
            let reason = if status == "expired" {
                "The link expired."
            } else if status != "reachable" {
                "Not answering right now."
            } else {
                "This link is read-only, so nothing can be moved over it."
            };
            options.push(json!({
                "environmentId": environment_id,
                "label": label,
                "projectId": null,
                "reason": reason,
            }));
            continue;
        }
        if not_git {
            options.push(json!({
                "environmentId": environment_id,
                "label": label,
                "projectId": null,
                "reason": "This thread's folder is not a Git repository with a commit, so it cannot move.",
            }));
            continue;
        }
        let project_id = thread.get("projectId").cloned().unwrap_or(Value::Null);
        options.push(json!({
            "environmentId": environment_id,
            "label": label,
            "projectId": project_id,
            "reason": null,
        }));
    }
    Ok(json!({ "options": options }))
}

pub async fn start(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let environment_id = input
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut thread = thread_of(state, thread_id)?;
    if thread
        .get("archivedAt")
        .map(|v| !v.is_null())
        .unwrap_or(false)
    {
        return Err(handoff_error("refused", "Unarchive the thread to move it."));
    }
    if is_fenced(&thread) {
        return Err(handoff_error("refused", STILL_FENCED));
    }
    let current = thread
        .get("handoff")
        .and_then(|h| h.get("state"))
        .and_then(Value::as_str);
    if matches!(current, Some("pending" | "departing" | "departed")) {
        return Err(handoff_error(
            "refused",
            format!("This thread's move is already {}.", current.unwrap()),
        ));
    }
    let listed = peer_links::list(state)
        .await
        .unwrap_or_else(|_| json!({ "links": [] }));
    let link = listed
        .get("links")
        .and_then(Value::as_array)
        .and_then(|links| {
            links
                .iter()
                .find(|l| l.get("environmentId").and_then(Value::as_str) == Some(environment_id))
                .cloned()
        });
    let Some(link) = link else {
        return Err(handoff_error("refused", "That environment is not linked."));
    };
    if link.get("access").and_then(Value::as_str) == Some("read-only") {
        return Err(handoff_error(
            "refused",
            "This link is read-only, so nothing can be moved over it.",
        ));
    }
    let cwd = thread_cwd(state, &thread).unwrap_or_default();
    if !cwd.is_empty() && !git_can_pack(&cwd) {
        return Err(handoff_error(
            "refused",
            "This thread's folder is not a Git repository with a commit, so it cannot move.",
        ));
    }
    let handoff_id = uuid::Uuid::new_v4().simple().to_string();
    let label = link.get("label").cloned().unwrap_or(json!(""));
    let project_id = input
        .get("projectId")
        .cloned()
        .or_else(|| thread.get("projectId").cloned());
    if running(state, thread_id) {
        if input.get("turnItemId").is_none() {
            return Err(handoff_error(
                "refused",
                "The thread is running a turn. Stop it, then move it.",
            ));
        }
        let pending = json!({
            "state": "pending",
            "handoffId": handoff_id,
            "environmentId": environment_id,
            "label": label,
            "projectId": project_id,
            "acceptedAt": now_iso(),
        });
        thread["handoff"] = pending.clone();
        thread["updatedAt"] = json!(now_iso());
        save_thread_payload(state, thread_id, &thread).map_err(|e| handoff_error("failed", e))?;
        return Ok(pending);
    }
    let moving = json!({
        "state": "departing",
        "handoffId": handoff_id,
        "environmentId": environment_id,
        "label": label,
        "projectId": project_id,
    });
    thread["handoff"] = moving.clone();
    thread["updatedAt"] = json!(now_iso());
    save_thread_payload(state, thread_id, &thread).map_err(|e| handoff_error("failed", e))?;

    // Import on the peer when the link can carry it; otherwise record the failure on the thread.
    match depart(state, thread_id, environment_id, &moving).await {
        Ok(done) => Ok(done),
        Err(message) => {
            let failed = json!({
                "state": "failed",
                "handoffId": handoff_id,
                "environmentId": environment_id,
                "label": label,
                "lastError": message,
            });
            if let Ok(mut latest) = thread_of(state, thread_id) {
                latest["handoff"] = failed.clone();
                latest["updatedAt"] = json!(now_iso());
                let _ = save_thread_payload(state, thread_id, &latest);
            }
            Ok(failed)
        }
    }
}

async fn depart(
    state: &AppState,
    thread_id: &str,
    environment_id: &str,
    moving: &Value,
) -> Result<Value, String> {
    let listed = peer_links::list(state)
        .await
        .map_err(|_| "The linked environment did not answer.".to_string())?;
    let link = listed
        .get("links")
        .and_then(Value::as_array)
        .and_then(|links| {
            links
                .iter()
                .find(|l| l.get("environmentId").and_then(Value::as_str) == Some(environment_id))
        })
        .ok_or_else(|| "That environment is not linked.".to_string())?;
    let url = link
        .get("urls")
        .and_then(Value::as_array)
        .and_then(|u| u.first())
        .and_then(Value::as_str)
        .ok_or_else(|| "The linked environment did not answer.".to_string())?;
    let origin = crate::integrations::origin_of(url)?;
    // Ask the peer for its descriptor so a peer that cannot import is reported, not hung.
    let desc = state
        .integrations
        .http
        .get(format!("{origin}/.well-known/t3/environment"))
        .send()
        .await
        .map_err(|_| {
            format!(
                "{} did not answer.",
                link.get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("The peer")
            )
        })?;
    if !desc.status().is_success() {
        return Err("The linked environment did not answer.".into());
    }
    let body: Value = desc.json().await.unwrap_or(Value::Null);
    if body
        .pointer("/capabilities/threadImport")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(
            "The linked environment cannot take a moved thread. Update it, then try again.".into(),
        );
    }
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or_else(|| "The thread was not found.".to_string())?;
    let messages = state
        .db
        .thread_projection(thread_id)
        .and_then(|p| p.get("messages").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|message| {
            let text = message.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() {
                return None;
            }
            Some(json!({
                "role": if message.get("role").and_then(Value::as_str) == Some("user") { "user" } else { "assistant" },
                "text": text.chars().take(200_000).collect::<String>(),
                "createdAt": message.get("createdAt").cloned().unwrap_or(json!(now_iso())),
            }))
        })
        .collect::<Vec<_>>();
    let project_id = moving
        .get("projectId")
        .cloned()
        .or_else(|| thread.get("projectId").cloned())
        .unwrap_or(Value::Null);
    let handoff_id = moving
        .get("handoffId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cwd = thread_cwd(state, &thread);
    let packed = if let Some(cwd) = cwd.as_deref().filter(|c| !c.is_empty()) {
        let dir = std::env::temp_dir().join(format!("t3-handoff-{handoff_id}"));
        std::fs::create_dir_all(&dir).map_err(|_| "No temp space for the move.".to_string())?;
        match pack_checkout(cwd, &handoff_id, &dir) {
            Ok(packed) => Some((dir, packed)),
            Err(message) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(message);
            }
        }
    } else {
        None
    };
    let mut args = json!({
        "source": {
            "environmentId": state.environment_id,
            "threadId": thread_id,
            "handoffId": handoff_id,
        },
        "projectId": project_id,
        "title": thread.get("title").cloned().unwrap_or(json!("Moved thread")),
        "modelSelection": thread.get("modelSelection").cloned().unwrap_or(json!({ "instanceId": "codex", "model": "gpt-6-luna" })),
        "runtimeMode": thread.get("runtimeMode").cloned().unwrap_or(json!("full-access")),
        "interactionMode": thread.get("interactionMode").cloned().unwrap_or(json!("default")),
        "messages": messages,
        "continuationPrompt": if packed.is_some() {
            DEFAULT_CONTINUATION
        } else {
            "This thread was moved here with its conversation. Continue where it left off."
        },
    });
    if let Some((dir, packed)) = packed {
        let upload = peer_links::call_peer_tool(
            state,
            environment_id,
            "t3_attachment_prepare_upload",
            json!({
                "upload": {
                    "type": "file",
                    "name": format!("{}.bundle", packed.snapshot.chars().take(12).collect::<String>()),
                    "mimeType": "application/x-git-bundle",
                    "sizeBytes": packed.bundle_bytes,
                }
            }),
        )
        .await;
        let uploaded = match upload {
            Ok(prepared) => {
                let relative = prepared
                    .get("relativeUrl")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        prepared
                            .get("uploadUrl")
                            .and_then(Value::as_str)
                            .and_then(|url| url.strip_prefix(&origin).map(str::to_string))
                    });
                match relative {
                    Some(path) => {
                        let bytes = std::fs::read(&packed.bundle_path).ok();
                        match bytes {
                            Some(bytes) => {
                                let url = if path.starts_with("http") {
                                    path
                                } else {
                                    format!("{origin}{path}")
                                };
                                state
                                    .integrations
                                    .http
                                    .post(url)
                                    .header("content-type", "application/x-git-bundle")
                                    .body(bytes)
                                    .send()
                                    .await
                                    .ok()
                                    .and_then(|res| {
                                        if res.status().as_u16() == 204 {
                                            prepared
                                                .get("attachmentId")
                                                .and_then(Value::as_str)
                                                .map(str::to_string)
                                        } else {
                                            None
                                        }
                                    })
                            }
                            None => None,
                        }
                    }
                    None => None,
                }
            }
            Err(_) => None,
        };
        let _ = std::fs::remove_dir_all(&dir);
        let Some(attachment_id) = uploaded else {
            return Err("The linked environment stopped answering mid-upload.".into());
        };
        args["bundle"] = json!({
            "attachmentId": attachment_id,
            "branch": packed.branch,
            "tip": packed.tip,
            "snapshot": packed.snapshot,
        });
    }
    let imported =
        peer_links::call_peer_tool(state, environment_id, "t3_thread_import", args).await?;
    let remote_id = imported
        .get("threadId")
        .or_else(|| imported.pointer("/thread/id"))
        .and_then(Value::as_str)
        .ok_or_else(|| "The linked environment did not return the moved thread.".to_string())?;
    let departed = json!({
        "state": "departed",
        "handoffId": moving.get("handoffId"),
        "environmentId": environment_id,
        "label": moving.get("label"),
        "threadId": remote_id,
    });
    if let Some(mut latest) = state.db.thread_payload(thread_id) {
        latest["handoff"] = departed.clone();
        latest["updatedAt"] = json!(now_iso());
        save_thread_payload(state, thread_id, &latest)?;
    }
    Ok(departed)
}

pub fn cancel(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    if let Some(item_id) = input.get("turnItemId").and_then(Value::as_str) {
        let projection = state
            .db
            .thread_projection(thread_id)
            .ok_or_else(|| handoff_error("not_found", "The thread was not found."))?;
        let item = projection
            .get("turnItems")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|i| i.get("id").and_then(Value::as_str) == Some(item_id))
                    .cloned()
            });
        let Some(mut item) = item else {
            return Err(handoff_error(
                "refused",
                "This request to move the thread was already answered.",
            ));
        };
        if item.get("handoffStatus").and_then(Value::as_str) != Some("pending") {
            return Err(handoff_error(
                "refused",
                "This request to move the thread was already answered.",
            ));
        }
        item["handoffStatus"] = json!("declined");
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?3 WHERE thread_id = ?1 AND turn_item_id = ?2",
                    rusqlite::params![thread_id, item_id, item.to_string()],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
            .map_err(|e| handoff_error("failed", e))?;
        return Ok(json!({}));
    }
    let mut thread = thread_of(state, thread_id)?;
    let handoff = thread.get("handoff").cloned().unwrap_or(Value::Null);
    let state_name = handoff.get("state").and_then(Value::as_str);
    let handoff_id = input.get("handoffId").and_then(Value::as_str);
    if !matches!(state_name, Some("pending" | "failed"))
        || (handoff_id.is_some() && handoff.get("handoffId").and_then(Value::as_str) != handoff_id)
    {
        return Err(handoff_error(
            "refused",
            "This thread has no move to cancel.",
        ));
    }
    thread.as_object_mut().map(|o| o.remove("handoff"));
    thread["updatedAt"] = json!(now_iso());
    save_thread_payload(state, thread_id, &thread).map_err(|e| handoff_error("failed", e))?;
    Ok(json!({}))
}

pub fn adopt(state: &AppState, input: &Value) -> Result<Value, RpcError> {
    let thread_id = input.get("threadId").and_then(Value::as_str).unwrap_or("");
    let mut thread = thread_of(state, thread_id)?;
    if !thread_id.starts_with("thread:import:") || thread.get("linkOrigin").is_none() {
        return Err(handoff_error(
            "refused",
            "This thread was not moved here from a linked environment.",
        ));
    }
    if thread
        .pointer("/linkOrigin/adopted")
        .and_then(Value::as_bool)
        != Some(true)
    {
        if let Some(origin) = thread.get_mut("linkOrigin").and_then(Value::as_object_mut) {
            origin.insert("adopted".into(), json!(true));
        }
        thread["updatedAt"] = json!(now_iso());
        save_thread_payload(state, thread_id, &thread).map_err(|e| handoff_error("failed", e))?;
    }
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::{insert_thread, test_state};

    #[tokio::test]
    async fn options_missing_thread() {
        let (_home, state) = test_state();
        let err = options(&state, &json!({ "threadId": "missing" }))
            .await
            .unwrap_err();
        match err {
            RpcError::Fail(v) => assert_eq!(v["reason"], "not_found"),
            _ => panic!("fail"),
        }
    }

    #[tokio::test]
    async fn adopt_refuses_ordinary_thread() {
        let (_home, state) = test_state();
        insert_thread(
            &state,
            &json!({
                "id": "thread-1",
                "projectId": "p1",
                "title": "Local",
                "providerInstanceId": "codex",
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        let err = adopt(&state, &json!({ "threadId": "thread-1" })).unwrap_err();
        match err {
            RpcError::Fail(v) => assert_eq!(v["_tag"], "ThreadHandoffError"),
            _ => panic!("fail"),
        }
    }

    #[tokio::test]
    async fn adopt_marks_imported_thread() {
        let (_home, state) = test_state();
        insert_thread(
            &state,
            &json!({
                "id": "thread:import:abc",
                "projectId": "p1",
                "title": "Moved",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
                "linkOrigin": { "environmentId": "env-peer", "access": "read-only" },
            }),
        );
        adopt(&state, &json!({ "threadId": "thread:import:abc" })).unwrap();
        let thread = state.db.thread_payload("thread:import:abc").unwrap();
        assert_eq!(thread["linkOrigin"]["adopted"], json!(true));
        assert_eq!(thread["linkOrigin"]["access"], "read-only");
        assert!(!is_fenced(&thread));
    }

    #[tokio::test]
    async fn cancel_without_move_is_refused() {
        let (_home, state) = test_state();
        insert_thread(
            &state,
            &json!({
                "id": "thread-2",
                "projectId": "p1",
                "title": "Local",
                "providerInstanceId": "codex",
                "createdAt": now_iso(),
                "updatedAt": now_iso(),
            }),
        );
        let err = cancel(&state, &json!({ "threadId": "thread-2" })).unwrap_err();
        match err {
            RpcError::Fail(v) => assert_eq!(v["reason"], "refused"),
            _ => panic!("fail"),
        }
    }

    #[test]
    fn packs_uncommitted_work() {
        if !std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rs3-pack-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        run(&["init"]);
        std::fs::write(dir.join("tracked.txt"), "one\n").unwrap();
        run(&["add", "tracked.txt"]);
        run(&["commit", "-m", "base"]);
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        std::fs::write(dir.join("extra.txt"), "loose\n").unwrap();
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let packed = pack_checkout(dir.to_str().unwrap(), "pack1", &out).unwrap();
        assert_ne!(packed.snapshot, packed.tip);
        assert!(packed.bundle_path.exists());
        let listed = std::process::Command::new("git")
            .args(["bundle", "list-heads"])
            .arg(&packed.bundle_path)
            .output()
            .unwrap();
        let heads = String::from_utf8_lossy(&listed.stdout);
        assert!(heads.contains(&packed.snapshot), "{heads}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
