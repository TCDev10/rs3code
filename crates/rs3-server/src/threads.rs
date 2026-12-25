//! Thread launch, messages and Codex sessions for the Rust server.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;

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

/// Handles orchestration.launchThread. Returns the RPC result.
pub async fn launch_thread(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    use crate::orchestration::{list, required};
    use crate::orchestration_commands::lookup_receipt;
    use sha2::{Digest, Sha256};

    let _launch = state.turns.launch.lock().unwrap();
    let now = now();
    let command = required(input, "commandId")?;
    let project = required(input, "projectId")?;
    let project_record = state.db.project(project).ok_or("Project not found")?;
    let default_model = json!({ "instanceId": "codex", "model": "gpt-6-luna" });
    let model = input.get("modelSelection").unwrap_or(&default_model);
    let provider = required(model, "instanceId")?;
    crate::orchestration::assert_provider_enabled(state, project, provider)?;
    required(model, "model")?;
    let title = input
        .get("title")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("New thread");
    let runtime = input
        .get("runtimeMode")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("full-access");
    let interaction = input
        .get("interactionMode")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("default");
    let default_strategy = json!({ "type": "root" });
    let workspace_strategy = input
        .get("workspaceStrategy")
        .filter(|value| !value.is_null())
        .unwrap_or(&default_strategy);
    let codex = crate::codex_app_server::is_codex(state, provider);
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
    let mut initial = input.get("initialMessage").map(|message| {
        let mut dispatch = message.clone();
        dispatch["type"] = json!("message.dispatch");
        dispatch["threadId"] = json!(thread_id);
        dispatch["commandId"] = json!(format!("{command}:initial-message"));
        if dispatch["messageId"].is_null() {
            dispatch["messageId"] = json!(format!("{thread_id}:{command}:initial-message"));
        }
        if !codex {
            dispatch["dispatchMode"] = json!({"type":"queue_after_active"});
        }
        dispatch
    });
    if initial.as_ref().is_some_and(|message| {
        list(message, "attachments").iter().any(|file| {
            file["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("pending-"))
        })
    }) && input["threadId"].as_str().is_none()
    {
        return Err("Uploaded attachments need a thread id at launch.".into());
    }
    let claims = if let Some(dispatch) = initial.as_mut() {
        if codex {
            Default::default()
        } else {
            crate::orchestration_attachments::command(state, dispatch)?
        }
    } else {
        Default::default()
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
        let workspace = crate::orchestration_workspace::prepare(
            state,
            &thread_id,
            &project_record,
            workspace_strategy,
        )?;
        let mut thread = json!({
            "createdBy": "user",
            "creationSource": input.get("creationSource").cloned().unwrap_or(json!("web")),
            "id": thread_id, "projectId": project, "title": title,
            "providerInstanceId": provider, "modelSelection": model.clone(),
            "runtimeMode":runtime, "interactionMode":interaction,
            "branch":workspace.branch, "worktreePath":workspace.path, "rs3TrackedWorktrees":workspace.tracked, "activeProviderThreadId":null,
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
        if input["generateTitle"] == true && initial.is_some() {
            thread["titleRegeneration"] = json!({"requestId":command,"startedAt":now});
        }
        let sequence = state.db.create_launched_thread(
            &thread,
            command,
            &now,
            if codex { None } else { initial.as_ref() },
        )?;
        if workspace_strategy.get("type").and_then(Value::as_str) == Some("worktree") {
            let cwd = state.db.project_root(project).unwrap_or_else(|| ".".into());
            crate::git_worktrees::begin_setup_for_launch(
                state,
                &thread_id,
                &cwd,
                workspace_strategy,
            );
        }
        sequence
    };
    drop(_launch);
    if !reused && prior.is_none() {
        if let Some(message) = input.get("initialMessage") {
            rename_temporary_worktree_branch(
                state,
                &thread_id,
                command,
                workspace_strategy,
                message,
            )
            .await;
        }
    }
    if let Some(dispatch) = initial {
        sequence = if codex {
            crate::codex_app_server::dispatch(state, &dispatch).await?
        } else {
            let sequence = crate::orchestration_runs::dispatch_message(state, &dispatch)?;
            crate::orchestration_runs::activate_queued(state, &thread_id)?;
            sequence
        };
        claims.keep();
        state.prompt_suggestions.clear(&thread_id);
        if input["generateTitle"] == true && prior.is_none() && !reused {
            crate::orchestration_title::generate(state, &thread_id, command, Some(&dispatch));
        }
    } else {
        claims.keep();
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

fn is_temporary_worktree_branch(branch: &str) -> bool {
    let normalized = branch.trim().to_lowercase();
    let hex = |token: &str| token.len() == 8 && token.chars().all(|c| c.is_ascii_hexdigit());
    for prefix in ["t3-", "t3/", "t3code-", "t3code/"] {
        if let Some(token) = normalized.strip_prefix(prefix) {
            if hex(token) {
                return true;
            }
        }
    }
    if let Some(token) = normalized.strip_prefix("t3code/") {
        let parts: Vec<&str> = token.split('-').collect();
        let lengths = [8, 4, 4, 4, 12];
        return parts.len() == 5
            && parts.iter().zip(lengths).all(|(part, len)| {
                part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit())
            });
    }
    false
}

/// Names a temporary worktree branch after the launch message, like the
/// TypeScript launch service. Failures keep the temporary name.
async fn rename_temporary_worktree_branch(
    state: &Arc<AppState>,
    thread_id: &str,
    command: &str,
    strategy: &Value,
    message: &Value,
) {
    let Some(thread) = state.db.thread_payload(thread_id) else {
        return;
    };
    let Some(branch) = thread["branch"].as_str().map(str::to_owned) else {
        return;
    };
    let Some(worktree) = thread["worktreePath"].as_str().map(str::to_owned) else {
        return;
    };
    let kind = strategy["type"].as_str().unwrap_or_default();
    if !(kind == "worktree" || kind == "existing_worktree")
        || !is_temporary_worktree_branch(&branch)
    {
        return;
    }
    let settings = state.settings.current();
    let project = thread["projectId"].as_str().unwrap_or_default();
    let overrides = &settings["projectSettingsOverrides"][project];
    let pick = |key: &str| {
        overrides
            .get(key)
            .cloned()
            .unwrap_or_else(|| settings[key].clone())
    };
    let writer = pick("sourceControlWriterModelSelection");
    let selection = if writer.is_null() {
        pick("textGenerationModelSelection")
    } else {
        writer
    };
    let naming = json!({
        "mode": pick("branchNamingMode"),
        "prefix": pick("branchNamePrefix"),
        "instructions": pick("branchNameInstructions"),
    });
    let attachments = crate::orchestration::list(message, "attachments").to_vec();
    let text = message["text"].as_str().unwrap_or_default();
    let Ok(generated) = crate::text_generation::generate_branch_name(
        state,
        &selection,
        &worktree,
        text,
        &attachments,
        Some(&naming),
        Some(project),
    )
    .await
    else {
        return;
    };
    if generated.is_empty() || generated == branch {
        return;
    }
    let target = if naming["mode"] == "custom" {
        generated
    } else {
        crate::git_actions::available_branch_name(&worktree, &generated)
    };
    if !crate::vcs::run_git(&worktree, &["check-ref-format", "--branch", &target]).ok {
        return;
    }
    let renamed = crate::vcs::run_git(&worktree, &["branch", "-m", "--", &branch, &target]);
    if !renamed.ok && crate::vcs::current_branch(&worktree).as_deref() != Some(target.as_str()) {
        return;
    }
    if let Some(tracked) = thread["rs3TrackedWorktrees"].as_object() {
        for path in tracked.keys() {
            let _ = crate::vcs::run_git(path, &["branch", "-m", "--", &branch, &target]);
        }
    }
    let update = json!({
        "type": "thread.metadata.update",
        "commandId": format!("{command}:branch-rename"),
        "threadId": thread_id,
        "branch": target,
        "worktreePath": worktree,
        "expectedBranch": branch,
        "expectedWorktreePath": worktree,
    });
    if let Ok(sequence) = state.db.thread_command(&update, &now()) {
        publish_shell(state, thread_id, sequence);
        publish_thread(state, thread_id);
    }
}

/// Handles orchestration.dispatchCommand.
pub async fn dispatch_command(state: &Arc<AppState>, incoming: &Value) -> Result<Value, String> {
    let mut normalized = incoming.clone();
    crate::orchestration_guest::attribute(state, &mut normalized)?;
    if normalized["type"] == "message.dispatch" {
        normalized.as_object_mut().unwrap().remove("createdBy");
        if !normalized["delegatedCompletion"].is_null() {
            return Err("Delegated result delivery is managed by the server".into());
        }
    }
    let kind = normalized
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let thread_id = normalized
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let codex = crate::codex_app_server::handles(&kind)
        && state.db.thread_payload(&thread_id).is_some_and(|thread| {
            crate::codex_app_server::is_codex(
                state,
                thread["providerInstanceId"].as_str().unwrap_or(""),
            )
        });
    let claims = if codex && matches!(kind.as_str(), "message.dispatch" | "queued-run.edit") {
        Default::default()
    } else {
        crate::orchestration_attachments::command(state, &mut normalized)?
    };
    let result = if kind == "thread.create" {
        create_from_command(state, &normalized).await
    } else if codex {
        let sequence = crate::codex_app_server::dispatch(state, &normalized).await?;
        Ok(json!({ "sequence": sequence }))
    } else {
        dispatch_claimed(state, &normalized)
    };
    if result.is_ok() {
        claims.keep();
        if kind == "message.dispatch" {
            state.prompt_suggestions.clear(&thread_id);
        }
        if kind == "thread.delete" {
            state.codex.retire(&thread_id);
        }
        if matches!(
            kind.as_str(),
            "thread.guest-message.dismiss" | "thread.guest-share.close" | "queued-run.edit"
        ) {
            let _ = crate::orchestration_attachments::drain_cleanup(state);
        }
    }
    result
}

fn dispatch_claimed(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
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
        return Err("thread.create must be handled asynchronously".into());
    }
    let thread_id = cmd
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind == "thread.group.set" && state.settings.current()["threadGroupsEnabled"] != true {
        return Err("Thread groups is off on this machine".into());
    }
    if matches!(kind, "thread.model-selection.set" | "provider.switch") {
        let thread = state
            .db
            .thread_payload(&thread_id)
            .ok_or("Thread not found")?;
        crate::orchestration::assert_provider_enabled(
            state,
            crate::orchestration::required(&thread, "projectId")?,
            crate::orchestration::required(&cmd["modelSelection"], "instanceId")?,
        )?;
    }
    let archived = state
        .db
        .thread_payload(&thread_id)
        .is_some_and(|thread| !thread["archivedAt"].is_null());
    let sequence = state.db.thread_command(cmd, &now)?;
    if kind == "thread.model-selection.set" {
        crate::claude_session::apply_model_selection(state, &thread_id, &cmd["modelSelection"]);
    }
    if kind == "thread.metadata.update" {
        if cmd["continuation"].is_object() {
            crate::orchestration_runs::activate_queued(state, &thread_id)?;
        }
        if cmd["regenerateTitle"] == true {
            crate::orchestration_title::generate(
                state,
                &thread_id,
                crate::orchestration::required(cmd, "commandId")?,
                None,
            );
        }
    }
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

async fn create_from_command(state: &Arc<AppState>, cmd: &Value) -> Result<Value, String> {
    let mut launch = cmd.clone();
    launch["workspaceStrategy"] = if cmd["worktreePath"].is_null() {
        json!({"type":"root", "branch":cmd["branch"]})
    } else {
        json!({"type":"existing_worktree", "branch":cmd["branch"], "worktreePath":cmd["worktreePath"]})
    };
    let result = launch_thread(state, &launch).await?;
    Ok(json!({"sequence":result["sequence"]}))
}

pub(crate) struct ProviderTurn {
    pub(crate) driver: &'static str,
    pub(crate) instance: String,
    pub(crate) interaction_mode: String,
    pub(crate) run: String,
    pub(crate) cwd: String,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) disabled_skills: Vec<String>,
    pub(crate) runtime_mode: String,
    pub(crate) native: Option<String>,
    pub(crate) last_seen_run: Option<u64>,
    pub(crate) text: String,
    pub(crate) message: Value,
}

impl ProviderTurn {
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
        let instance = run["providerInstanceId"].as_str().unwrap_or("codex");
        let settings = state.settings.current();
        let project = thread["projectId"].as_str().unwrap_or_default();
        let mut disabled_skills = std::collections::BTreeMap::<String, String>::new();
        for name in crate::orchestration::list(&settings, "disabledSkills")
            .iter()
            .filter_map(Value::as_str)
        {
            disabled_skills.insert(name.to_lowercase(), name.to_owned());
        }
        for (rules, enabled) in [
            (
                &settings["projectSettingsOverrides"][project]["disabledSkills"],
                false,
            ),
            (&thread["toolOverrides"]["skills"], true),
        ] {
            for (name, rule) in rules.as_object().into_iter().flatten() {
                let key = name.to_lowercase();
                if rule.as_bool() == Some(enabled) {
                    disabled_skills.remove(&key);
                } else if rule.as_bool() == Some(!enabled) {
                    disabled_skills
                        .entry(key)
                        .or_insert_with(|| name.to_owned());
                }
            }
        }
        let mut disabled_skills: Vec<String> = disabled_skills.into_values().collect();
        disabled_skills.sort();
        let cwd = thread_cwd(state, thread);
        let history = if run["freshContext"] == true {
            None
        } else {
            state.db.provider_history(id, instance, &cwd)
        };
        let legacy = || {
            if run["freshContext"] != true && thread["providerInstanceId"] == instance {
                state.db.native_thread_id(id)
            } else {
                None
            }
        };
        let (native, last_seen_run) = match history {
            Some((native, ordinal)) => (Some(native), Some(ordinal)),
            None => (legacy(), None),
        };
        Self {
            driver: crate::orchestration::provider_driver(state, instance).unwrap_or("unsupported"),
            instance: instance.to_owned(),
            interaction_mode: thread["interactionMode"]
                .as_str()
                .unwrap_or("default")
                .to_owned(),
            run: run["id"].as_str().unwrap_or_default().to_owned(),
            cwd,
            model: selection["model"].as_str().map(str::to_owned),
            effort: effort.map(str::to_owned),
            disabled_skills,
            runtime_mode: thread["runtimeMode"]
                .as_str()
                .unwrap_or("full-access")
                .to_owned(),
            native,
            last_seen_run,
            message: crate::orchestration_attachments::resolve(state, id, message),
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

#[cfg(unix)]
pub(crate) struct TurnProcessTree(libc::pid_t);

#[cfg(unix)]
impl TurnProcessTree {
    pub(crate) fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
        child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|id| *id > 0)
            .map(Self)
            .ok_or_else(|| std::io::Error::other("Codex process group is unavailable"))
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
pub(crate) struct TurnProcessTree {
    _job: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl TurnProcessTree {
    pub(crate) fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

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
