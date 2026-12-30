//! Thread launch, messages and Codex sessions for the Rust server.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// encodeURIComponent leaves A-Z a-z 0-9 - _ . ! ~ * ' ( ) unescaped.
pub(crate) fn encode_uri_component(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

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

fn preparing_run(state: &AppState, thread_id: &str) -> Option<String> {
    let projection = state.db.thread_projection(thread_id)?;
    projection["runs"].as_array()?.iter().find_map(|run| {
        (run["status"] == "preparing")
            .then(|| run["id"].as_str().map(str::to_owned))
            .flatten()
    })
}

async fn await_launch_workspace(state: &Arc<AppState>, thread_id: &str) -> Result<(), String> {
    loop {
        let Some(notify) = state
            .turns
            .workspace_holds
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
        else {
            break;
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !state
            .turns
            .workspace_holds
            .lock()
            .unwrap()
            .contains_key(thread_id)
        {
            break;
        }
        if let Some(projection) = state.db.thread_projection(thread_id) {
            let bound = !projection["thread"]["worktreePath"].is_null();
            let active = projection["runs"].as_array().is_some_and(|runs| {
                runs.iter().any(|run| {
                    matches!(
                        run["status"].as_str(),
                        Some("starting" | "running" | "waiting")
                    )
                })
            });
            if bound || active {
                break;
            }
        }
        notified.await;
    }
    if let Some(failure) = state
        .turns
        .workspace_failures
        .lock()
        .unwrap()
        .get(thread_id)
        .cloned()
    {
        let bound = state
            .db
            .thread_payload(thread_id)
            .is_some_and(|thread| !thread["worktreePath"].is_null());
        if !bound {
            return Err(format!(
                "This thread's worktree could not be created, so it will not run in the project's own checkout. Launch a new thread to try again. {failure}"
            ));
        }
    }
    // Once the worktree is bound, a blocking setup script can still hold it: the message
    // is refused rather than started before setup finishes, as the TS orchestrator does.
    let held = state
        .turns
        .workspace_holds
        .lock()
        .unwrap()
        .contains_key(thread_id);
    if held {
        let active = state
            .db
            .thread_projection(thread_id)
            .is_some_and(|projection| {
                projection["runs"].as_array().is_some_and(|runs| {
                    runs.iter().any(|run| {
                        matches!(
                            run["status"].as_str(),
                            Some("starting" | "running" | "waiting")
                        )
                    })
                })
            });
        if !active {
            return Err(format!(
                "Thread {thread_id} is still preparing its worktree. Send the message once its worktree is set up."
            ));
        }
    }
    Ok(())
}

/// Whether a reused thread's first message seeds its title, as the TS message dispatch
/// decides for a message carrying titleSeed: the thread has no messages and was not
/// named on purpose.
fn reused_thread_takes_title_seed(thread: &Value, has_messages: bool, seed: &str) -> bool {
    if has_messages {
        return false;
    }
    let title = thread["title"].as_str().unwrap_or_default().trim();
    let placeholder = title.rsplit_once(" thread ").is_some_and(|(_, number)| {
        !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
    });
    let named_on_purpose = thread["titleRenamed"] == true
        || (thread["forkedFrom"].is_null()
            && thread["lineage"]["sideChat"] != true
            && !title.is_empty()
            && title != "New thread"
            && !placeholder
            && title != seed.trim());
    !named_on_purpose
}

/// A first message that is only /compact or /logout, with no attachments.
fn is_native_maintenance(message: &Value) -> bool {
    let attachments_empty = message
        .get("attachments")
        .and_then(Value::as_array)
        .is_none_or(|items| items.is_empty());
    let text = message["text"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    attachments_empty && (text == "/compact" || text == "/logout")
}

/// Whether the launch's first message starts title generation, as the TS message
/// dispatch decides: a title seed on a thread that was not named on purpose, or a
/// user's maintenance command on a thread that was not renamed.
fn launch_message_seeds_title(
    thread: &Value,
    has_messages: bool,
    message: &Value,
    created_by: &str,
) -> bool {
    let maintenance = is_native_maintenance(message);
    let seed = message.get("titleSeed").and_then(Value::as_str);
    let seeds_untitled = seed.is_some()
        && reused_thread_takes_title_seed(thread, has_messages, seed.unwrap_or_default());
    if !maintenance && seeds_untitled {
        return true;
    }
    maintenance && created_by == "user" && thread["titleRenamed"] != true && !has_messages
}

/// Handles orchestration.launchThread. Returns the RPC result.

fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    crate::orchestration_checkpoints::git(cwd)
        .args(args)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn git_text(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = crate::orchestration_checkpoints::git(cwd)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn is_git_repository(cwd: &Path) -> bool {
    git_ok(cwd, &["rev-parse", "--is-inside-work-tree"])
}

/// Whether the folder is not a Git repository. A repository Git cannot read is not
/// "no repository", as the TS non-Git check treats a failed detection.

fn repository_detection_failed(cwd: &Path) -> bool {
    let output = crate::orchestration_checkpoints::git(cwd)
        .env("LC_ALL", "C")
        .args([
            "rev-parse",
            "--is-inside-work-tree",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .output();
    let Ok(output) = output else {
        return false;
    };
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let first = stdout.lines().next().unwrap_or("").trim();
        if first == "true" {
            return false;
        }
        let git_dir = git_text(cwd, &["rev-parse", "--absolute-git-dir"]);
        let Some(git_dir) = git_dir else {
            return true;
        };
        let metadata = canonical(Path::new(&git_dir));
        let here = canonical(cwd);
        return !(here == metadata || here.starts_with(&metadata));
    }
    !is_non_git_project(cwd)
}

fn is_non_git_project(cwd: &Path) -> bool {
    let output = crate::orchestration_checkpoints::git(cwd)
        .env("LC_ALL", "C")
        .args([
            "rev-parse",
            "--is-inside-work-tree",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .output();
    let Ok(output) = output else {
        // Git itself is missing: TS treats that probe as no repository.
        return true;
    };
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let first = stdout.lines().next().unwrap_or("").trim();
        if first == "true" {
            return false;
        }
        // Outside its work tree: inside the git dir is not a repository, otherwise Git cannot use it.
        let git_dir = git_text(cwd, &["rev-parse", "--absolute-git-dir"]);
        let Some(git_dir) = git_dir else {
            return false;
        };
        let metadata = canonical(Path::new(&git_dir));
        let here = canonical(cwd);
        return here == metadata || here.starts_with(&metadata);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout.starts_with("false")
        || stderr.lines().any(|line| {
            line.starts_with("fatal: not a git repository")
                || line.starts_with("fatal: cannot use bare repository")
        })
        || !cwd.exists()
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn is_submodule_folder(folder: &Path) -> bool {
    let mut owner = folder.parent();
    while let Some(dir) = owner {
        if is_git_repository(dir) {
            let declared = std::fs::read_to_string(dir.join(".gitmodules")).unwrap_or_default();
            let relative = folder
                .strip_prefix(dir)
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            return declared.lines().any(|line| {
                let line = line.trim();
                line.strip_prefix("path")
                    .and_then(|rest| rest.trim().strip_prefix('='))
                    .is_some_and(|value| value.trim() == relative)
            });
        }
        owner = dir.parent();
    }
    false
}

fn same_drive_root(left: &Path, right: &Path) -> bool {
    left.components().next() == right.components().next()
}

fn has_commit(cwd: &Path, reference: &str) -> bool {
    let commit = format!("{reference}^{{commit}}");
    match crate::orchestration_checkpoints::git(cwd)
        .args(["rev-parse", "--verify", "--end-of-options", &commit])
        .output()
    {
        // A Git failure counts as a commit, as the TS hasCommit error does.
        Err(_) => true,
        Ok(output) => output.status.success(),
    }
}

fn has_ref_named(cwd: &Path, reference: &str) -> bool {
    if reference.contains(['*', '?', '[', '\\']) {
        return false;
    }
    let pattern = format!("refs/**/{reference}");
    git_text(
        cwd,
        &["for-each-ref", "--count=1", "--format=%(refname)", &pattern],
    )
    .is_some_and(|text| !text.is_empty())
}

fn remote_names(cwd: &Path) -> Vec<String> {
    let mut names: Vec<String> = git_text(cwd, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    names.sort_by(|left, right| right.len().cmp(&left.len()));
    names
}

fn resolve_base_remote(cwd: &Path, base: &str) -> Option<(String, String)> {
    let remotes = remote_names(cwd);
    let local_ref = format!("refs/heads/{base}");
    let listed = git_text(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)\t%(upstream:remotename)\t%(upstream:remoteref)",
            &local_ref,
        ],
    )
    .unwrap_or_default();
    let local = listed.lines().find_map(|line| {
        let mut parts = line.split('\t');
        let name = parts.next()?;
        (name == local_ref).then(|| {
            (
                parts.next().unwrap_or("").to_owned(),
                parts.next().unwrap_or("").to_owned(),
            )
        })
    });
    let target = if let Some((remote, merge)) = local {
        if remotes.iter().any(|name| name == &remote) && merge.starts_with("refs/heads/") {
            Some((remote, merge["refs/heads/".len()..].to_owned()))
        } else {
            None
        }
    } else {
        remotes.iter().find_map(|remote| {
            base.strip_prefix(&format!("{remote}/"))
                .map(|branch| (remote.clone(), branch.to_owned()))
        })
    };
    let (remote, branch) = target.unwrap_or_else(|| ("origin".to_owned(), base.to_owned()));
    let bad = branch == "HEAD"
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.contains("@{")
        || branch.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '|')
        });
    (remotes.iter().any(|name| name == &remote) && !bad).then_some((remote, branch))
}

fn fetch_base_commit(cwd: &Path, base: &str) -> bool {
    let Some((remote, branch)) = resolve_base_remote(cwd, base) else {
        return false;
    };
    let remote_ref = format!("{remote}/{branch}");
    let spec = format!("+refs/heads/{branch}:refs/remotes/{remote_ref}");
    if !git_ok(
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", &remote, &spec],
    ) {
        return false;
    }
    let verify = format!("refs/remotes/{remote_ref}^{{commit}}");
    git_ok(cwd, &["rev-parse", "--verify", "--quiet", &verify])
}

fn resolves_in(cwd: &Path, base: &str, from_origin: bool) -> bool {
    if from_origin && fetch_base_commit(cwd, base) {
        return true;
    }
    if has_ref_named(cwd, base) {
        return true;
    }
    !has_commit(cwd, "HEAD")
}

struct TaskPlan {
    project_is_repository: bool,
    repositories: Vec<PathBuf>,
}

fn task_plan(
    project: &Value,
    root: &Path,
    selected: Option<&Vec<Value>>,
) -> Result<Option<TaskPlan>, String> {
    let tracked_stored = project["trackedFolders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let folders = crate::workspace_files::project_folders_for_launch(root, &tracked_stored);
    let project_root = canonical(root);
    let mut classified = Vec::new();
    for folder in &folders {
        let Some(path) = folder["path"].as_str() else {
            continue;
        };
        let folder_path = canonical(Path::new(path));
        classified.push((
            folder_path.clone(),
            is_git_repository(&folder_path),
            is_submodule_folder(&folder_path),
        ));
    }
    let tracked: Vec<PathBuf> = classified
        .iter()
        .filter(|(path, git, submodule)| *git && !*submodule && *path != project_root)
        .map(|(path, _, _)| path.clone())
        .collect();
    let selected_len = selected.map(Vec::len).unwrap_or(0);
    let layout = crate::workspace_files::project_has_worktree_layout(root);
    if tracked.is_empty() && selected_len == 0 && !layout {
        return Ok(None);
    }
    let mut reachable = Vec::new();
    let mut unreachable = Vec::new();
    for path in &tracked {
        if same_drive_root(&project_root, path) {
            reachable.push(path.clone());
        } else {
            unreachable.push(path.clone());
        }
    }
    let with_commits = |paths: Vec<PathBuf>| {
        paths
            .into_iter()
            .filter(|path| has_commit(path, "HEAD") || !path.exists())
            .collect::<Vec<_>>()
    };
    let repositories = if let Some(selected) = selected {
        let mut chosen = Vec::new();
        for requested in selected {
            let Some(raw) = requested["path"].as_str() else {
                continue;
            };
            let requested_path = canonical(Path::new(raw));
            let found = classified
                .iter()
                .find(|(path, _, _)| *path == requested_path);
            if found.is_some_and(|(_, _, submodule)| *submodule) {
                continue;
            }
            let title = project["title"].as_str().unwrap_or_default();
            match found {
                None => {
                    return Err(format!(
                        "\"{raw}\" is not a tracked folder of project \"{title}\"."
                    ))
                }
                Some((path, git, _)) if !*git || *path == project_root => {
                    return Err(format!(
                        "\"{raw}\" is not a Git repository, so it cannot get a worktree."
                    ))
                }
                Some((path, _, _)) if unreachable.iter().any(|other| other == path) => {
                    return Err(format!(
                        "\"{}\" shares no common root with the project folder {}, so the two cannot be laid out in one worktree folder.",
                        path.display(),
                        project_root.display()
                    ))
                }
                Some((path, _, _)) => chosen.push(path.clone()),
            }
        }
        with_commits(chosen)
    } else {
        let eligible = with_commits(reachable);
        if eligible.len() <= 8 {
            eligible
        } else {
            Vec::new()
        }
    };
    Ok(Some(TaskPlan {
        project_is_repository: is_git_repository(root),
        repositories,
    }))
}

/// Client launch preflight: a non-Git project folder without task repositories launches at the
/// root, and a worktree request is refused before the thread exists when its base or branch
/// cannot be used, as the TS launch RPC does.
pub(crate) fn prepare_client_launch(state: &AppState, input: &mut Value) -> Result<(), String> {
    let Some(project_id) = input
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(());
    };
    let strategy = input
        .get("workspaceStrategy")
        .cloned()
        .unwrap_or(json!({"type":"root"}));
    if strategy["type"] != "worktree" {
        return Ok(());
    }
    let selected = strategy["repositories"].as_array();
    let selected_empty = selected.is_none_or(|items| items.is_empty());
    if selected_empty {
        if let Some(project) = state.db.project(&project_id) {
            let root = PathBuf::from(project["workspaceRoot"].as_str().unwrap_or_default());
            if is_non_git_project(&root)
                && !crate::workspace_files::is_scratch_project(state, &project_id)
            {
                let plan = task_plan(&project, &root, None)?;
                if plan.is_none() {
                    input["workspaceStrategy"] = json!({"type":"root"});
                    return Ok(());
                }
            }
        }
    }
    let strategy = input
        .get("workspaceStrategy")
        .cloned()
        .unwrap_or(json!({"type":"root"}));
    if strategy["type"] != "worktree" {
        return Ok(());
    }
    if crate::workspace_files::is_scratch_project(state, &project_id) {
        return Ok(());
    }
    if let Some(command) = input.get("commandId").and_then(Value::as_str) {
        let conn = state.db.conn.lock().unwrap();
        let accepted: bool = conn
            .query_row(
                "SELECT status = 'accepted' FROM orchestration_v2_command_receipts WHERE command_id = ?1",
                [command],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or(false);
        if accepted {
            return Ok(());
        }
    }
    let Some(project) = state.db.project(&project_id) else {
        return Ok(());
    };
    let root = PathBuf::from(project["workspaceRoot"].as_str().unwrap_or_default());
    let selected = strategy["repositories"].as_array();
    let plan = task_plan(&project, &root, selected)?;
    if plan
        .as_ref()
        .is_some_and(|plan| !plan.project_is_repository)
    {
        return Ok(());
    }
    let title = project["title"].as_str().unwrap_or_default().to_owned();
    let root_text = root.to_string_lossy().into_owned();
    let repository = crate::orchestration_checkpoints::git(&root)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    match repository {
        // Git could not be run: TypeScript treats a failed repositoryRoot probe as unknown and does not reject.
        Err(_) => return Ok(()),
        Ok(output) if output.status.success() => {}
        Ok(_) => {
            // repositoryRoot is null. If isGitRepository succeeds, TypeScript says it is not a repository.
            // It is unusable only when that detection itself fails.
            if repository_detection_failed(&root) {
                return Err(format!(
                    "Git cannot use the repository of project \"{title}\" ({root_text}), so it cannot get a worktree. Check the repository's Git configuration, such as a core.worktree that points outside the project folder."
                ));
            }
            return Err(format!(
                "Project \"{title}\" ({root_text}) is not a Git repository."
            ));
        }
    }
    let base = strategy["baseRef"].as_str().unwrap_or("HEAD").to_owned();
    let verify = if base == "-" {
        "@{-1}".to_owned()
    } else {
        base.clone()
    };
    let from_origin = strategy["startFromOrigin"] == true;
    let mut base_resolves = base.starts_with(':') || has_commit(&root, &verify);
    if !base_resolves {
        base_resolves = resolves_in(&root, &base, from_origin);
    }
    if !base_resolves {
        if let Some(plan) = &plan {
            for repository in &plan.repositories {
                if has_commit(repository, &verify) || resolves_in(repository, &base, from_origin) {
                    base_resolves = true;
                    break;
                }
            }
        }
    }
    if !base_resolves {
        return Err(format!(
            "Base ref \"{base}\" does not resolve to a commit in project \"{title}\" ({root_text})."
        ));
    }
    let Some(branch) = strategy["branch"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let branches = git_text(
        &root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .unwrap_or_default();
    let local: Vec<String> = branches
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if local.iter().any(|existing| existing == &branch) {
        return Err(format!(
            "Branch \"{branch}\" already exists in project \"{title}\"."
        ));
    }
    if is_temporary_worktree_branch(&branch) {
        return Ok(());
    }
    if let Some(conflicting) = local.iter().find(|existing| {
        existing.starts_with(&format!("{branch}/")) || branch.starts_with(&format!("{existing}/"))
    }) {
        return Err(format!(
            "Branch \"{branch}\" cannot be created in project \"{title}\": branch \"{conflicting}\" exists."
        ));
    }
    Ok(())
}

pub async fn launch_thread(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    use crate::orchestration::{list, required};
    use crate::orchestration_commands::lookup_receipt;
    use sha2::{Digest, Sha256};

    let _launch = state.turns.launch.lock().unwrap();
    let now = now();
    let command = required(input, "commandId")?;
    let project = required(input, "projectId")?;
    let project_record = state.db.project(project).ok_or("Project not found")?;
    // A project whose clone is still running, or failed, takes no new thread, as the TS
    // launch service rejects commands during a clone.
    {
        let clones = state.git.clones.lock().unwrap();
        if let Some(clone) = clones.get(project) {
            match clone.snapshot.get("phase").and_then(Value::as_str) {
                Some("done") | None => {}
                Some("running") => return Err("The repository is still being cloned.".into()),
                Some(_) => {
                    return Err("The repository was not cloned. Retry the clone first.".into())
                }
            }
        }
    }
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
    let requested_strategy = input
        .get("workspaceStrategy")
        .filter(|value| !value.is_null())
        .unwrap_or(&default_strategy);
    // Scratch has no Git repository: a worktree request launches at the root, in the
    // thread's own Scratch folder, as the TS launch service normalizes it.
    let scratch = crate::workspace_files::is_scratch_project(state, project);
    let root_strategy = json!({ "type": "root" });
    let requested_strategy = if scratch && requested_strategy["type"] == "worktree" {
        &root_strategy
    } else {
        requested_strategy
    };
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
        None => {
            // A retry that sent no thread id reuses the thread its accepted create receipt
            // named. Otherwise the id is random, as the TypeScript launch allocates it.
            let recovered = {
                let conn = state.db.conn.lock().unwrap();
                conn.query_row(
                    "SELECT thread_id FROM orchestration_v2_command_receipts WHERE command_id = ?1 AND status = 'accepted' AND command_type = 'thread.create'",
                    [command],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
            };
            recovered.unwrap_or_else(|| {
                format!(
                    "thread:project:{}:{}",
                    encode_uri_component(project),
                    uuid::Uuid::new_v4()
                )
            })
        }
    };
    // A root launch in the Scratch project gets a folder of its own for the thread.
    let scratch_folder = if scratch
        && requested_strategy["type"] == "root"
        && crate::orchestration_commands::lookup_receipt(
            &state.db.conn.lock().unwrap(),
            command,
            if input["reuseExistingThread"] == true {
                "thread.metadata.update"
            } else {
                "thread.create"
            },
            &thread_id,
        )?
        .is_none()
    {
        let text = input
            .get("initialMessage")
            .and_then(|message| message["text"].as_str())
            .unwrap_or(title);
        Some(crate::workspace_files::claim_scratch_folder(
            state, &thread_id, text,
        )?)
    } else {
        None
    };
    let scratch_strategy = scratch_folder
        .as_ref()
        .map(|folder| json!({"type":"existing_worktree","worktreePath":folder}));
    let workspace_strategy = scratch_strategy.as_ref().unwrap_or(requested_strategy);
    let mut initial = input.get("initialMessage").map(|message| {
        let mut dispatch = message.clone();
        dispatch["type"] = json!("message.dispatch");
        dispatch["threadId"] = json!(thread_id);
        dispatch["commandId"] = json!(format!("{command}:initial-message"));
        if dispatch["messageId"].is_null() {
            // TypeScript allocates message:thread:{threadId}:ordinal:1:{uuid} when the client sends none.
            dispatch["messageId"] = json!(format!(
                "message:thread:{}:ordinal:1:{}",
                encode_uri_component(&thread_id),
                uuid::Uuid::new_v4()
            ));
        }
        dispatch["dispatchMode"] =
            json!({"type":"defer_start","workspaceStrategy":workspace_strategy});
        // The first message runs with the launch's model, as the TS launch dispatch does.
        dispatch["modelSelection"] = model.clone();
        // The first message records who launched the thread, as the TS launch does.
        for field in ["createdBy", "creationSource"] {
            if let Some(value) = input.get(field).filter(|value| !value.is_null()) {
                dispatch[field] = value.clone();
            }
        }
        if input["generateTitle"] == true {
            dispatch["titleSeed"] = input.get("title").cloned().unwrap_or(Value::Null);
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
    // A new thread carries its first message itself, so a Codex launch claims the
    // message's attachments here instead of in the Codex dispatch that then replays it.
    let claims = if let Some(dispatch) = initial.as_mut() {
        crate::orchestration_attachments::command(state, dispatch)?
    } else {
        Default::default()
    };
    let message_accepted_before = input.get("initialMessage").is_some()
        && lookup_receipt(
            &state.db.conn.lock().unwrap(),
            &format!("{command}:initial-message"),
            "message.dispatch",
            &thread_id,
        )?
        .is_some();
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
        let (branch, worktree_path) =
            crate::orchestration_workspace::launch_fields(&project_record, workspace_strategy);
        let mut thread = json!({
            "createdBy": input.get("createdBy").filter(|value| !value.is_null()).cloned().unwrap_or(json!("user")),
            "creationSource": input.get("creationSource").cloned().unwrap_or(json!("web")),
            "id": thread_id, "projectId": project, "title": title,
            "providerInstanceId": provider, "modelSelection": model.clone(),
            "runtimeMode":runtime, "interactionMode":interaction,
            "branch":branch, "worktreePath":worktree_path, "rs3TrackedWorktrees":{}, "activeProviderThreadId":null,
            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
            "forkedFrom": null,
            "createdAt": now, "updatedAt": now, "archivedAt": null, "settledOverride": null,
            "settledAt": null, "lastVisitedAt": null, "deletedAt": null,
        });
        for field in [
            "titleRenamed",
            "toolOverrides",
            "group",
            "importedNativeThread",
            "linkOrigin",
            "delegatedFrom",
            "workflowRun",
        ] {
            if let Some(value) = input.get(field) {
                if field == "titleRenamed" && value != true {
                    continue;
                }
                if field != "group" || state.settings.current()["threadGroupsEnabled"] == true {
                    thread[field] = value.clone();
                }
            }
        }
        if let Some(message) = initial.as_ref() {
            let created_by = input["createdBy"].as_str().unwrap_or("user");
            if launch_message_seeds_title(&thread, false, message, created_by) {
                if let Some(seed) = message.get("titleSeed").and_then(Value::as_str) {
                    thread["title"] = json!(seed);
                }
                thread["titleRegeneration"] = json!({"requestId":command,"startedAt":now});
            }
        }
        // A new thread's claim carries its first message in the same transaction, as the
        // TS launch does, so a failure cannot leave the thread without its message.
        let carried = initial.as_ref();
        let sequence = state
            .db
            .create_launched_thread(&thread, command, &now, carried)?;
        sequence
    };
    let fresh = prior.is_none();
    let has_initial = initial.is_some();
    let has_worktree = workspace_strategy.get("type").and_then(Value::as_str) == Some("worktree");
    // An empty launch has no run to resume: its retry prepares the worktree again
    // while the thread has none, as an interrupted or cancelled setup leaves it.
    let resumes_empty_worktree = prior.is_some()
        && initial.is_none()
        && has_worktree
        && state
            .db
            .thread_payload(&thread_id)
            .is_some_and(|thread| thread["worktreePath"].is_null());
    let holds_workspace = (fresh || resumes_empty_worktree) && initial.is_none() && has_worktree;
    if holds_workspace {
        state.turns.hold_workspace(&thread_id);
    }
    drop(_launch);
    if let Some(dispatch) = initial {
        // An agent's launch can land on a thread a replay or a concurrent launch created
        // with broader modes; the message is refused then, as the TS launch refuses it.
        // The user's own clients launch into their own drafts, whatever modes those hold.
        if input["createdBy"] == "agent" && !message_accepted_before {
            if let Some(thread) = state.db.thread_payload(&thread_id) {
                let rank = |mode: &str| match mode {
                    "approval-required" => 0,
                    "auto-accept-edits" => 1,
                    "auto" => 2,
                    _ => 3,
                };
                let limit_runtime = input["runtimeMode"].as_str().unwrap_or("full-access");
                let limit_interaction = input["interactionMode"].as_str().unwrap_or("default");
                let thread_runtime = thread["runtimeMode"].as_str().unwrap_or("full-access");
                let thread_interaction = thread["interactionMode"].as_str().unwrap_or("default");
                if rank(thread_runtime) > rank(limit_runtime)
                    || (thread_interaction == "default" && limit_interaction == "plan")
                {
                    return Err("The thread's mode is above the launch's mode limit".into());
                }
            }
        }
        // A reused thread takes its first message in a command of its own. When that
        // message carries a title seed and the thread has no messages, a thread that was
        // not named on purpose takes the seed and generates its title, as the TS
        // message dispatch does. The generation request is that message's command.
        let mut seed_title = false;
        if reused && input["reuseExistingThread"] == true && !message_accepted_before {
            if let Some(projection) = state.db.thread_projection(&thread_id) {
                let thread = &projection["thread"];
                let created_by = dispatch["createdBy"]
                    .as_str()
                    .or_else(|| input["createdBy"].as_str())
                    .unwrap_or("user");
                seed_title = launch_message_seeds_title(
                    thread,
                    !list(&projection, "messages").is_empty(),
                    &dispatch,
                    created_by,
                );
                if seed_title {
                    let request = dispatch["commandId"].as_str().unwrap_or(command).to_owned();
                    let mut updated = thread.clone();
                    if let Some(seed) = dispatch["titleSeed"].as_str() {
                        updated["title"] = json!(seed);
                    }
                    let title = updated["title"].as_str().unwrap_or_default().to_owned();
                    updated["titleRegeneration"] = json!({"requestId": request, "startedAt": now});
                    updated["updatedAt"] = json!(now);
                    let conn = state.db.conn.lock().unwrap();
                    let _ = conn.execute(
                        "UPDATE orchestration_v2_projection_threads SET payload_json=?2, title=?3, updated_at=?4 WHERE thread_id=?1 AND deleted_at IS NULL",
                        rusqlite::params![thread_id, updated.to_string(), title, now],
                    );
                    let _ = crate::db::Database::append_thread_event(
                        &conn,
                        &thread_id,
                        "thread.metadata-updated",
                        &request,
                        &now,
                        &updated,
                    );
                }
            }
        }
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
        } else if seed_title {
            let request = dispatch["commandId"].as_str().unwrap_or(command).to_owned();
            crate::orchestration_title::generate(state, &thread_id, &request, Some(&dispatch));
        } else if !reused
            && prior.is_none()
            && state
                .db
                .thread_payload(&thread_id)
                .is_some_and(|thread| thread["titleRegeneration"]["requestId"] == command)
        {
            crate::orchestration_title::generate(state, &thread_id, command, Some(&dispatch));
        }
    } else {
        claims.keep();
    }
    if has_initial {
        // A retried launch schedules its preparing run again; a run already preparing is left alone.
        if let Some(run) = preparing_run(state, &thread_id) {
            crate::orchestration_prepare::start(state, &thread_id, &run, &run);
        }
    } else if fresh || resumes_empty_worktree {
        crate::orchestration_prepare::start_launch_workspace(
            state,
            &thread_id,
            workspace_strategy,
            holds_workspace,
        );
    }
    publish_shell(state, &thread_id, sequence);
    let projection = state
        .db
        .thread_projection(&thread_id)
        .ok_or("Thread projection missing")?;
    // Only a repeat of the final write counts as resumed: an empty launch that found its
    // receipt, or an initial message that was already accepted, as the TS launch replies.
    let resumed = if has_initial {
        message_accepted_before
    } else {
        prior.is_some()
    };
    let mut reply = json!({"threadId":thread_id, "projection":projection, "resumed":resumed});
    if has_initial {
        reply["sequence"] = json!(sequence);
    }
    Ok(reply)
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
pub(crate) async fn rename_temporary_worktree_branch(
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
    let generated = kind == "worktree" && strategy.get("branch").is_none_or(Value::is_null);
    if !(kind == "worktree" || kind == "existing_worktree")
        || !(generated || is_temporary_worktree_branch(&branch))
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
    // Threads that share this worktree follow the renamed branch, archived ones included.
    let mut visited = std::collections::HashSet::from([thread_id.to_owned()]);
    loop {
        let sharing: Vec<String> = {
            let conn = state.db.conn.lock().unwrap();
            let mut stmt = match conn.prepare(
                "SELECT thread_id FROM orchestration_v2_projection_threads
                  WHERE deleted_at IS NULL
                    AND json_extract(payload_json,'$.worktreePath')=?1
                    AND json_extract(payload_json,'$.branch')=?2",
            ) {
                Ok(stmt) => stmt,
                Err(_) => break,
            };
            let rows = stmt.query_map(rusqlite::params![worktree, branch], |row| {
                row.get::<_, String>(0)
            });
            match rows {
                Ok(rows) => rows
                    .filter_map(Result::ok)
                    .filter(|id| !visited.contains(id))
                    .collect(),
                Err(_) => break,
            }
        };
        if sharing.is_empty() {
            break;
        }
        for id in sharing {
            visited.insert(id.clone());
            let update = json!({
                "type": "thread.metadata.update",
                "commandId": format!("{command}:branch-rename:{id}"),
                "threadId": id,
                "branch": target,
                "expectedBranch": branch,
                "expectedWorktreePath": worktree,
            });
            if let Ok(sequence) = state.db.thread_command(&update, &now()) {
                publish_shell(state, &id, sequence);
                publish_thread(state, &id);
            }
        }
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
    if kind == "message.dispatch"
        && matches!(
            normalized["dispatchMode"]["type"]
                .as_str()
                .unwrap_or("start_immediately"),
            "start_immediately" | "queue_after_active"
        )
    {
        await_launch_workspace(state, &thread_id).await?;
    }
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

    #[test]
    fn reused_thread_title_seed_follows_the_typescript_rule() {
        let seed = "Fix login";
        let untitled = json!({"title": "New thread", "forkedFrom": null, "lineage": {}});
        assert!(reused_thread_takes_title_seed(&untitled, false, seed));
        // A thread named on purpose keeps its title.
        let named = json!({"title": "Issue 42", "forkedFrom": null, "lineage": {}});
        assert!(!reused_thread_takes_title_seed(&named, false, seed));
        let renamed =
            json!({"title": "New thread", "titleRenamed": true, "forkedFrom": null, "lineage": {}});
        assert!(!reused_thread_takes_title_seed(&renamed, false, seed));
        // The seed itself, an agent placeholder, a fork and a side chat are not chosen titles.
        let same = json!({"title": "Fix login", "forkedFrom": null, "lineage": {}});
        assert!(reused_thread_takes_title_seed(&same, false, seed));
        let placeholder = json!({"title": "Codex thread 3", "forkedFrom": null, "lineage": {}});
        assert!(reused_thread_takes_title_seed(&placeholder, false, seed));
        let fork = json!({"title": "Issue 42", "forkedFrom": {"type": "run"}, "lineage": {}});
        assert!(reused_thread_takes_title_seed(&fork, false, seed));
        let side = json!({"title": "Issue 42", "forkedFrom": null, "lineage": {"sideChat": true}});
        assert!(reused_thread_takes_title_seed(&side, false, seed));
        // A thread that already has messages is not seeded.
        assert!(!reused_thread_takes_title_seed(&untitled, true, seed));
    }
}
