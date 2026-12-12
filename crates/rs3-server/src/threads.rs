//! Thread launch, messages and Codex sessions for the Rust server.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

pub fn now() -> String {
    iso(now_ms())
}

pub(crate) fn publish_shell(state: &AppState, thread_id: &str, sequence: i64) {
    if let Some(shell) = state.db.thread_shell(thread_id) {
        let archived = shell
            .get("archivedAt")
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let _ = state.shell_changes.send(json!({
            "kind": "thread.updated",
            "sequence": sequence,
            "location": if archived { "archive" } else { "active" },
            "thread": shell,
        }));
    }
}

pub(crate) fn publish_thread(state: &AppState, thread_id: &str) {
    if let Some(projection) = state.db.thread_projection(thread_id) {
        let sequence = state.db.max_sequence();
        let _ = state.thread_changes.send((
            thread_id.to_string(),
            json!({ "kind": "snapshot", "snapshotSequence": sequence, "projection": projection }),
        ));
    }
}

pub(crate) fn thread_cwd(state: &AppState, thread: &Value) -> String {
    if let Some(w) = thread.get("worktreePath").and_then(Value::as_str) {
        return w.to_string();
    }
    thread
        .get("projectId")
        .and_then(Value::as_str)
        .and_then(|p| state.db.project_root(p))
        .unwrap_or_else(|| state.t3_home.join("scratch").to_string_lossy().into_owned())
}

pub(crate) fn resolve_workspace(
    state: &AppState,
    id: &str,
    root: &str,
    strategy: &Value,
) -> Result<(Value, Value), String> {
    use crate::orchestration::required;
    use crate::orchestration_checkpoints::git;
    use sha2::{Digest, Sha256};
    use std::path::Path;

    let root = Path::new(root);
    let branch = strategy["branch"].as_str();
    let current_branch = |cwd: &Path| {
        git(cwd)
            .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    match required(strategy, "type")? {
        "root" => Ok((
            branch
                .map(str::to_owned)
                .or_else(|| current_branch(root))
                .into(),
            Value::Null,
        )),
        "existing_worktree" => {
            let path = Path::new(required(strategy, "worktreePath")?);
            if !path.is_absolute() || !path.is_dir() {
                return Err("Worktree path is unavailable".into());
            }
            Ok((
                branch
                    .map(str::to_owned)
                    .or_else(|| current_branch(path))
                    .into(),
                json!(path),
            ))
        }
        "worktree" => {
            let base = required(strategy, "baseRef")?;
            if base.starts_with('-') || base.starts_with(':') {
                return Err("Invalid base ref".into());
            }
            if strategy["repositories"]
                .as_array()
                .is_some_and(|paths| !paths.is_empty())
            {
                return Err("Tracked repository worktrees require the task-folder service".into());
            }
            let start = if strategy["startFromOrigin"] == true {
                let name = base.strip_prefix("refs/heads/").unwrap_or(base);
                let fetch = git(root)
                    .args(["fetch", "--no-tags", "--", "origin", name])
                    .output()
                    .map_err(|error| error.to_string())?;
                if !fetch.status.success() {
                    return Err("Could not fetch the worktree base from origin".into());
                }
                "FETCH_HEAD"
            } else {
                base
            };
            let resolved = git(root)
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(format!("{start}^{{commit}}"))
                .output()
                .map_err(|error| error.to_string())?;
            if !resolved.status.success() {
                return Err("Worktree base does not resolve to a commit".into());
            }
            let commit = String::from_utf8_lossy(&resolved.stdout);
            let digest = format!("{:x}", Sha256::digest(id.as_bytes()));
            let dest = state.t3_home.join("worktrees").join(&digest[..24]);
            std::fs::create_dir_all(dest.parent().unwrap()).map_err(|error| error.to_string())?;
            let generated = format!("t3/{}", &digest[..16]);
            let branch = branch.unwrap_or(&generated);
            if !git(root)
                .args(["check-ref-format", "--branch", branch])
                .output()
                .map_err(|error| error.to_string())?
                .status
                .success()
                || branch.starts_with('-')
                || branch.starts_with('@')
            {
                return Err("Invalid worktree branch".into());
            }
            let created = git(root)
                .args(["worktree", "add", "-b", branch, "--"])
                .arg(&dest)
                .arg(commit.trim())
                .output()
                .map_err(|error| error.to_string())?;
            if !created.status.success() {
                return Err("Could not create the worktree".into());
            }
            Ok((json!(branch), json!(dest)))
        }
        _ => Err("Invalid workspace strategy".into()),
    }
}

/// Handles orchestration.launchThread. Returns the RPC result.
pub fn launch_thread(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    use crate::orchestration::required;
    use crate::orchestration_commands::lookup_receipt;
    use sha2::{Digest, Sha256};

    let _launch = state.turns.launch.lock().unwrap();
    let now = now();
    let command = required(input, "commandId")?;
    let project = required(input, "projectId")?;
    let root = state.db.project_root(project).ok_or("Project not found")?;
    let model = input
        .get("modelSelection")
        .ok_or("modelSelection is required")?;
    let provider = required(model, "instanceId")?;
    crate::orchestration::assert_codex_enabled(state, project, provider)?;
    required(model, "model")?;
    let title = required(input, "title")?;
    let runtime = required(input, "runtimeMode")?;
    let interaction = required(input, "interactionMode")?;
    if let Some(message) = input.get("initialMessage") {
        if message["text"].as_str().is_none() {
            return Err("Initial message text is required".into());
        }
    }
    let mut reused = false;
    let thread_id = match input["threadId"].as_str() {
        Some(id) => id.to_owned(),
        None if input["reuseExistingThread"] == true => {
            return Err("Reusing a thread requires a thread ID".into())
        }
        None => format!("thread:rs3:{:x}", Sha256::digest(command.as_bytes())),
    };
    let kind = if input["reuseExistingThread"] == true {
        "thread.metadata.update"
    } else {
        "thread.create"
    };
    let prior = lookup_receipt(&state.db.conn.lock().unwrap(), command, kind, &thread_id)?;
    let mut sequence = if let Some(sequence) = prior {
        let thread = state
            .db
            .thread_payload(&thread_id)
            .ok_or("Thread not found")?;
        if thread["projectId"] != project {
            return Err("Thread belongs to a different project".into());
        }
        reused = true;
        sequence
    } else if input["reuseExistingThread"] == true {
        let thread = state
            .db
            .thread_payload(&thread_id)
            .ok_or("Thread not found")?;
        if thread["projectId"] != project || !thread["archivedAt"].is_null() {
            return Err("Thread is not reusable in this project".into());
        }
        reused = true;
        state.db.thread_command(
            &json!({
                "type":kind, "commandId":command, "threadId":thread_id, "expectedEmpty":true,
            }),
            &now,
        )?
    } else {
        if state.db.thread_payload(&thread_id).is_some() {
            return Err("Thread ID is already in use".into());
        }
        let (branch, worktree) =
            resolve_workspace(state, &thread_id, &root, &input["workspaceStrategy"])?;
        let mut thread = json!({
            "createdBy": "user",
            "creationSource": input.get("creationSource").cloned().unwrap_or(json!("web")),
            "id": thread_id, "projectId": project, "title": title,
            "providerInstanceId": provider, "modelSelection": model,
            "runtimeMode":runtime, "interactionMode":interaction,
            "branch": branch, "worktreePath": worktree, "activeProviderThreadId": null,
            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
            "forkedFrom": null,
            "createdAt": now, "updatedAt": now, "archivedAt": null, "settledOverride": null,
            "settledAt": null, "lastVisitedAt": null, "deletedAt": null,
        });
        for field in ["titleRenamed", "toolOverrides", "group"] {
            if let Some(value) = input.get(field) {
                if field != "group" || state.settings.current()["threadGroupsEnabled"] == true {
                    thread[field] = value.clone();
                }
            }
        }
        state.db.create_thread(&thread, command, &now)?
    };
    if let Some(message) = input.get("initialMessage") {
        let mut dispatch = message.clone();
        dispatch["threadId"] = json!(thread_id);
        dispatch["commandId"] = json!(format!("{command}:initial-message"));
        if dispatch["messageId"].is_null() {
            dispatch["messageId"] = json!(format!("{thread_id}:{command}:initial-message"));
        }
        dispatch["dispatchMode"] = json!({"type":"queue_after_active"});
        sequence = crate::orchestration_runs::dispatch_message(state, &dispatch)?;
    }
    publish_shell(state, &thread_id, sequence);
    let projection = state
        .db
        .thread_projection(&thread_id)
        .ok_or("Thread projection missing")?;
    Ok(
        json!({"threadId":thread_id, "projection":projection, "resumed":reused, "sequence":sequence}),
    )
}

/// Handles orchestration.dispatchCommand.
pub fn dispatch_command(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
    let now = now();
    if let Some(sequence) = crate::orchestration_runs::command(state, cmd)? {
        return Ok(json!({"sequence":sequence}));
    }
    if matches!(kind, "thread.fork" | "thread.merge_back") {
        let sequence = crate::orchestration_lineage::transfer(state, cmd)?;
        return Ok(json!({"sequence":sequence}));
    }
    if let Some(sequence) = crate::orchestration_delegation::command(state, cmd)? {
        return Ok(json!({"sequence":sequence}));
    }
    if kind == "thread.created.record" {
        let sequence = crate::orchestration_lineage::record_created(state, cmd)?;
        return Ok(json!({"sequence":sequence}));
    }
    if kind == "thread.create" {
        return create_from_command(state, cmd);
    }
    let thread_id = cmd
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind == "thread.group.set" && state.settings.current()["threadGroupsEnabled"] != true {
        return Err("Thread groups is off on this machine".into());
    }
    let archived = state
        .db
        .thread_payload(&thread_id)
        .is_some_and(|thread| !thread["archivedAt"].is_null());
    let sequence = state.db.thread_command(cmd, &now)?;
    if kind == "thread.delete" && state.db.thread_payload(&thread_id).is_none() {
        let _ = state.shell_changes.send(json!({
            "kind": "thread.removed", "sequence": sequence, "location": if archived { "archive" } else { "active" }, "threadId": thread_id,
        }));
    } else if !thread_id.is_empty() {
        publish_shell(state, &thread_id, sequence);
        publish_thread(state, &thread_id);
    }
    Ok(json!({ "sequence": sequence }))
}

fn create_from_command(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
    let mut launch = cmd.clone();
    launch["workspaceStrategy"] = if cmd["worktreePath"].is_null() {
        json!({"type":"root", "branch":cmd["branch"]})
    } else {
        json!({"type":"existing_worktree", "branch":cmd["branch"], "worktreePath":cmd["worktreePath"]})
    };
    let result = launch_thread(state, &launch)?;
    Ok(json!({"sequence":result["sequence"]}))
}

pub(crate) struct CodexTurn {
    run: String,
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    runtime_mode: String,
    native: Option<String>,
    text: String,
}

impl CodexTurn {
    pub(crate) fn new(
        state: &AppState,
        thread: &Value,
        run: &Value,
        message: &Value,
        context: &str,
    ) -> Self {
        let id = thread["id"].as_str().unwrap_or_default();
        let selection = &run["modelSelection"];
        let effort = crate::orchestration::list(selection, "options")
            .iter()
            .find(|option| matches!(option["id"].as_str(), Some("reasoningEffort" | "thinking")))
            .and_then(|option| option["value"].as_str());
        Self {
            run: run["id"].as_str().unwrap_or_default().to_owned(),
            cwd: thread_cwd(state, thread),
            model: selection["model"].as_str().map(str::to_owned),
            effort: effort.map(str::to_owned),
            runtime_mode: thread["runtimeMode"]
                .as_str()
                .unwrap_or("full-access")
                .to_owned(),
            native: if run["freshContext"] == true {
                None
            } else {
                state.db.native_thread_id(id)
            },
            text: {
                let message = message["text"].as_str().unwrap_or_default();
                if context.is_empty() {
                    message.to_owned()
                } else {
                    format!("Conversation context from a related thread:\n\n{context}\n\nCurrent user message:\n\n{message}")
                }
            },
        }
    }
}

pub(crate) async fn run_codex(
    state: &AppState,
    thread_id: &str,
    turn: CodexTurn,
    mut cancelled: oneshot::Receiver<()>,
) -> Option<Result<String, String>> {
    match execute_codex(state, thread_id, turn, &mut cancelled).await {
        Ok(outcome) => outcome.map(Ok),
        Err(error) => Some(Err(error)),
    }
}

async fn execute_codex(
    state: &AppState,
    thread_id: &str,
    turn: CodexTurn,
    cancelled: &mut oneshot::Receiver<()>,
) -> Result<Option<String>, String> {
    if !matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        return Ok(None);
    }
    std::fs::create_dir_all(&turn.cwd).map_err(|error| error.to_string())?;
    let mut cmd = tokio::process::Command::new("codex");
    cmd.arg("exec");
    if let Some(native) = &turn.native {
        if native.starts_with('-') {
            return Err("Invalid provider session ID".into());
        }
        cmd.arg("resume").arg(native);
    }
    cmd.arg("--json").arg("--skip-git-repo-check");
    if let Some(model) = &turn.model {
        cmd.arg("-m").arg(model);
    }
    if let Some(effort) = turn
        .effort
        .filter(|effort| effort.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        cmd.arg("-c")
            .arg(format!("model_reasoning_effort=\"{effort}\""));
    }
    let sandbox = match turn.runtime_mode.as_str() {
        "full-access" => "danger-full-access",
        "read-only" => "read-only",
        _ => "workspace-write",
    };
    if turn.native.is_some() {
        cmd.arg("-c").arg(format!("sandbox_mode=\"{sandbox}\""));
    } else {
        cmd.arg("-s").arg(sandbox);
    }
    cmd.arg("-").current_dir(&turn.cwd).kill_on_drop(true);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start Codex: {e}"))?;
    let mut process_tree = TurnProcessTree::attach(&child).map_err(|error| error.to_string())?;
    let mut input = child.stdin.take().ok_or("Codex stdin is unavailable")?;
    let stdout = child.stdout.take().ok_or("Codex stdout is unavailable")?;
    let mut lines = BufReader::new(stdout).lines();
    let send = async move {
        input
            .write_all(turn.text.as_bytes())
            .await
            .map_err(|_| "Could not send Codex input")?;
        input
            .shutdown()
            .await
            .map_err(|_| "Could not close Codex input")
    };
    let read = async {
        let mut reply = String::new();
        while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event["type"].as_str() {
                Some("thread.started") => {
                    if let Some(id) = event["thread_id"].as_str() {
                        state.db.set_native_thread_id(thread_id, id);
                    }
                }
                Some("item.started" | "item.updated" | "item.completed")
                    if event["item"]["type"] == "command_execution" =>
                {
                    let _ = crate::orchestration_work::record_command(
                        state,
                        thread_id,
                        &turn.run,
                        &event["item"],
                        event["type"] == "item.completed",
                    );
                }
                Some("item.completed") if event["item"]["type"] == "agent_message" => {
                    if let Some(text) = event["item"]["text"].as_str() {
                        if !reply.is_empty() {
                            reply.push_str("\n\n");
                        }
                        reply.push_str(text);
                    }
                }
                Some("turn.failed" | "error") => return Err("Codex reported a turn failure".into()),
                _ => {}
            }
        }
        Ok::<_, String>(reply)
    };

    let collect = async { tokio::try_join!(async { send.await.map_err(str::to_owned) }, read) };
    let reply = tokio::select! {
        biased;
        _ = &mut *cancelled => None,
        result = collect => Some(result?.1),
    };
    let status = if reply.is_some() {
        tokio::select! {
            biased;
            _ = &mut *cancelled => None,
            result = child.wait() => Some(result.map_err(|error| error.to_string())?),
        }
    } else {
        None
    };
    match status {
        None => {
            drop(process_tree);
            let _ = child.kill().await;
            Ok(None)
        }
        Some(status) => {
            process_tree.exited();
            if status.success() {
                Ok(reply)
            } else {
                Err(format!("Codex exited with {status}"))
            }
        }
    }
}

#[cfg(unix)]
struct TurnProcessTree(libc::pid_t);

#[cfg(unix)]
impl TurnProcessTree {
    fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
        child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|id| *id > 0)
            .map(Self)
            .ok_or_else(|| std::io::Error::other("Codex process group is unavailable"))
    }

    fn exited(&mut self) {
        self.0 = 0;
    }
}

#[cfg(unix)]
impl Drop for TurnProcessTree {
    fn drop(&mut self) {
        // This group was created for the child immediately before spawn.
        if self.0 > 0 {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
}

#[cfg(windows)]
struct TurnProcessTree {
    _job: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl TurnProcessTree {
    fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        let process = child
            .raw_handle()
            .ok_or_else(|| std::io::Error::other("Codex process handle is unavailable"))?;
        // Closing the owned job handle ends subprocesses started by this turn.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { _job: job })
        }
    }

    fn exited(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_the_process_tree_terminates_the_owned_process() {
        #[cfg(windows)]
        let mut command = {
            let mut command = tokio::process::Command::new("powershell.exe");
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::WriteLine('ready'); Start-Sleep -Seconds 30",
            ]);
            command.creation_flags(0x0800_0000);
            command
        };
        #[cfg(unix)]
        let mut command = {
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", "echo ready; exec sleep 30"])
                .process_group(0);
            command
        };
        let mut child = command
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let process_tree = TurnProcessTree::attach(&child).unwrap();
        let mut handle = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), handle.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.as_deref(), Some("ready"));
        assert!(child.try_wait().unwrap().is_none());
        drop(process_tree);
        tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
    }
}
