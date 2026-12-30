use crate::orchestration::{list, required};
use crate::orchestration_checkpoints::git;
use crate::state::AppState;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_output(command: &mut Command) -> Result<String, String> {
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Git rejected the workspace operation".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn current_branch(path: &Path) -> Option<String> {
    git_output(git(path).args(["symbolic-ref", "--quiet", "--short", "HEAD"])).ok()
}

fn commit(repo: &Path, base: &str, from_origin: bool, fallback: bool) -> Result<String, String> {
    let verify = |reference: &str| {
        git_output(
            git(repo)
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(format!("{reference}^{{commit}}")),
        )
    };
    if from_origin {
        let branch = base.strip_prefix("refs/heads/").unwrap_or(base);
        let upstream = git_output(
            git(repo)
                .args(["for-each-ref", "--format=%(upstream:remotename)"])
                .arg(format!("refs/heads/{branch}")),
        )
        .ok()
        .filter(|remote| !remote.is_empty());
        let remote = upstream.as_deref().unwrap_or("origin");
        let remote_ref = git_output(
            git(repo)
                .args(["for-each-ref", "--format=%(upstream:remoteref)"])
                .arg(format!("refs/heads/{branch}")),
        )
        .ok()
        .filter(|reference| !reference.is_empty());
        if git_output(git(repo).args([
            "fetch",
            "--no-tags",
            "--",
            remote,
            remote_ref.as_deref().unwrap_or(branch),
        ]))
        .is_ok()
        {
            return verify("FETCH_HEAD");
        }
        if !fallback {
            return Err("Could not fetch the worktree base".into());
        }
    }
    let base = if base == "-" { "@{-1}" } else { base };
    verify(base).or_else(|_| {
        if fallback {
            verify("HEAD")
        } else {
            Err("Worktree base does not resolve to a commit".into())
        }
    })
}

struct Worktree {
    source: PathBuf,
    target: PathBuf,
    branch: String,
    commit: String,
}

impl Worktree {
    fn create(&self) -> Result<bool, String> {
        if self.target.exists() {
            let path = self
                .target
                .canonicalize()
                .map_err(|error| error.to_string())?;
            let registered =
                git_output(git(&self.source).args(["worktree", "list", "--porcelain"]))?
                    .lines()
                    .filter_map(|line| line.strip_prefix("worktree "))
                    .any(|candidate| {
                        Path::new(candidate).canonicalize().ok().as_ref() == Some(&path)
                    });
            if registered && current_branch(&self.target).as_deref() == Some(&self.branch) {
                return Ok(false);
            }
            return Err("Worktree path already exists".into());
        }
        let parent = self.target.parent().ok_or("Worktree path has no parent")?;
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        git_output(
            git(&self.source)
                .args(["worktree", "add", "-b", &self.branch, "--"])
                .arg(&self.target)
                .arg(&self.commit),
        )?;
        // Submodule checkout failures are warnings, as in the TS launch service.
        if self.target.join(".gitmodules").is_file() {
            let _ = git_output(git(&self.target).args([
                "submodule",
                "update",
                "--init",
                "--recursive",
            ]));
        }
        Ok(true)
    }

    fn remove_created(&self) {
        if git_output(
            git(&self.source)
                .args(["worktree", "remove", "--"])
                .arg(&self.target),
        )
        .is_ok()
        {
            let _ = git_output(git(&self.source).args(["branch", "-d", "--", &self.branch]));
        }
    }
}

pub(crate) struct Workspace {
    pub(crate) branch: Value,
    pub(crate) path: Value,
    pub(crate) tracked: Map<String, Value>,
}

/// Branch and worktree path stored when a thread is launched, before any worktree exists.
pub(crate) fn launch_fields(project: &Value, strategy: &Value) -> (Value, Value) {
    let branch = strategy
        .get("branch")
        .filter(|value| !value.is_null())
        .cloned();
    match strategy["type"].as_str().unwrap_or("root") {
        "existing_worktree" => {
            let path = strategy.get("worktreePath").cloned().unwrap_or(Value::Null);
            // An existing worktree records its checkout's branch only once preparation binds it.
            (branch.unwrap_or(Value::Null), path)
        }
        "worktree" => (branch.unwrap_or(Value::Null), Value::Null),
        _ => {
            let root = project["workspaceRoot"].as_str().unwrap_or("");
            let branch = branch.unwrap_or_else(|| {
                current_branch(Path::new(root))
                    .map(Value::from)
                    .unwrap_or(Value::Null)
            });
            (branch, Value::Null)
        }
    }
}

/// Temporary branch of a new worktree, t3/<8 hex> like the TS launch service, or the
/// configured static prefix when branch naming is static.
fn temporary_branch(state: &AppState, project: &Value, key: &str) -> String {
    let token = &key[..8];
    let branch = format!("t3/{token}");
    let settings = state.settings.current();
    let project_id = project["id"].as_str().unwrap_or_default();
    let overrides = &settings["projectSettingsOverrides"][project_id];
    let pick = |name: &str| {
        overrides
            .get(name)
            .cloned()
            .unwrap_or_else(|| settings[name].clone())
    };
    if pick("branchNamingMode") != "static" {
        return branch;
    }
    crate::text_generation::format_generated_branch_name(
        token,
        Some(&json!({"mode":"static","prefix":pick("branchNamePrefix")})),
    )
}

pub(crate) fn prepare(
    state: &AppState,
    id: &str,
    project: &Value,
    strategy: &Value,
) -> Result<Workspace, String> {
    let root = Path::new(required(project, "workspaceRoot")?);
    let branch = strategy["branch"].as_str();
    let workspace = match required(strategy, "type")? {
        "root" => Workspace {
            branch: json!(branch.map(str::to_owned).or_else(|| current_branch(root))),
            path: Value::Null,
            tracked: Map::new(),
        },
        "existing_worktree" => {
            let path = Path::new(required(strategy, "worktreePath")?);
            if !path.is_absolute() || !path.is_dir() {
                return Err("Worktree path is unavailable".into());
            }
            Workspace {
                branch: json!(branch.map(str::to_owned).or_else(|| current_branch(path))),
                path: json!(path),
                tracked: Map::new(),
            }
        }
        "worktree" => {
            let base = required(strategy, "baseRef")?;
            if base.starts_with(':') || (base.starts_with('-') && base != "-") {
                return Err("Invalid base ref".into());
            }
            let key = format!("{:x}", Sha256::digest(id.as_bytes()));
            let target = state.t3_home.join("worktrees").join(&key[..24]);
            let generated = temporary_branch(state, project, &key);
            let branch = branch.unwrap_or(&generated);
            if branch.starts_with('-') || branch.starts_with('@') {
                return Err("Invalid worktree branch".into());
            }
            git_output(git(root).args(["check-ref-format", "--branch", branch]))?;
            let from_origin = strategy["startFromOrigin"] == true;
            let root_commit = commit(root, base, from_origin, false)?;
            let mut worktrees = vec![Worktree {
                source: root.to_owned(),
                target: target.clone(),
                branch: branch.into(),
                commit: root_commit,
            }];
            let tracked = list(project, "trackedFolders");
            let selection = strategy["repositories"].as_array();
            let paths: Vec<_> = if let Some(selected) = selection {
                selected
                    .iter()
                    .map(|path| required(path, "path"))
                    .collect::<Result<_, _>>()?
            } else if tracked.len() <= 8 {
                tracked
                    .iter()
                    .filter_map(|path| path["path"].as_str())
                    .collect()
            } else {
                Vec::new()
            };
            let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
            let mut mapped = Map::new();
            for path in paths {
                if mapped.contains_key(path) {
                    continue;
                }
                if !tracked.iter().any(|tracked| tracked["path"] == path) {
                    return Err("Selected worktree repository is not tracked by the project".into());
                }
                let source = Path::new(path);
                let canonical = source
                    .canonicalize()
                    .map_err(|_| "Tracked repository is unavailable")?;
                let top = git_output(git(source).args(["rev-parse", "--show-toplevel"]))?;
                if Path::new(&top).canonicalize().ok().as_ref() != Some(&canonical) {
                    continue;
                }
                if canonical == canonical_root {
                    continue;
                }
                let local = if let Ok(relative) = canonical.strip_prefix(&canonical_root) {
                    target.join(relative)
                } else {
                    let hash = format!("{:x}", Sha256::digest(path.as_bytes()));
                    target.with_extension("repositories").join(&hash[..24])
                };
                let head = commit(source, base, from_origin, true)?;
                worktrees.push(Worktree {
                    source: source.into(),
                    target: local.clone(),
                    branch: branch.into(),
                    commit: head,
                });
                mapped.insert(path.to_owned(), json!(local));
            }
            let mut created: Vec<&Worktree> = Vec::new();
            for worktree in &worktrees {
                match worktree.create() {
                    Ok(true) => created.push(worktree),
                    Ok(false) => {}
                    Err(error) => {
                        for worktree in created.into_iter().rev() {
                            worktree.remove_created();
                        }
                        return Err(error);
                    }
                }
            }
            Workspace {
                branch: json!(branch),
                path: json!(target),
                tracked: mapped,
            }
        }
        _ => return Err("Invalid workspace strategy".into()),
    };
    Ok(workspace)
}
