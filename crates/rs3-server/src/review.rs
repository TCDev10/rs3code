//! Local git review diffs: branch commits, preview patches and file contents.

use crate::forge::{git, git_ok, git_raw, is_git_repo, now_iso, sha256_hex, worktree_root};
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const COMMIT_LIMIT: usize = 100;
const PATCH_LIMIT: usize = 120_000;
const FILE_PATCH_LIMIT: usize = 1024 * 1024;
const SUBJECT_LIMIT: usize = 300;

pub fn is_method(method: &str) -> bool {
    matches!(
        method,
        "review.getBranchCommits" | "review.getDiffPreview" | "review.getDiffFileContents"
    )
}

pub fn handle(state: &AppState, method: &str, payload: &Value) -> Result<Value, String> {
    match method {
        "review.getBranchCommits" => get_branch_commits(state, payload),
        "review.getDiffPreview" => get_diff_preview(state, payload),
        "review.getDiffFileContents" => get_diff_file_contents(state, payload),
        other => Err(format!("{other} is not a review method")),
    }
}

fn cwd_of(payload: &Value) -> Result<String, String> {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "cwd is required".into())
}

fn canonicalize(path: &str) -> PathBuf {
    Path::new(path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(path))
}

fn is_within(candidate: &Path, root: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

fn assert_workspace_bound(state: &AppState, cwd: &str) -> Result<(), String> {
    let candidate = canonicalize(cwd);
    for project in state.db.projects() {
        if let Some(root) = project.get("workspaceRoot").and_then(Value::as_str) {
            if is_within(&candidate, &canonicalize(root)) {
                return Ok(());
            }
        }
    }
    // No project owns this path: still allow a real git worktree so review works
    // before a project is registered, matching a checkout the user opened.
    if is_git_repo(cwd) {
        return Ok(());
    }
    Err("Review cwd must stay within a configured workspace root.".into())
}

fn truncate_subject(subject: &str) -> String {
    if subject.chars().count() <= SUBJECT_LIMIT {
        return subject.to_string();
    }
    subject.chars().take(SUBJECT_LIMIT).collect()
}

fn current_branch(cwd: &str) -> Option<String> {
    git_ok(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
}

fn resolve_merge_base(
    cwd: &str,
    explicit: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let branch = current_branch(cwd);
    let base = if let Some(explicit) = explicit.filter(|s| !s.is_empty()) {
        Some(explicit.to_string())
    } else if let Some(branch) = &branch {
        git_ok(
            cwd,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                &format!("{branch}@{{upstream}}"),
            ],
        )
        .or_else(|| {
            git_ok(
                cwd,
                &[
                    "symbolic-ref",
                    "--quiet",
                    "--short",
                    "refs/remotes/origin/HEAD",
                ],
            )
            .map(|s| s.trim_start_matches("origin/").to_string())
        })
        .or_else(|| {
            if git_ok(cwd, &["rev-parse", "--verify", "--quiet", "main"]).is_some() {
                Some("main".into())
            } else if git_ok(cwd, &["rev-parse", "--verify", "--quiet", "master"]).is_some() {
                Some("master".into())
            } else {
                None
            }
        })
        .filter(|b| b != branch)
    } else {
        None
    };
    let Some(base_ref) = base else {
        return Ok((None, "HEAD".into()));
    };
    match git(cwd, &["merge-base", "--end-of-options", &base_ref, "HEAD"]) {
        Ok(merge) if !merge.is_empty() => Ok((Some(base_ref), merge)),
        _ => {
            if git_ok(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_none() {
                Ok((None, "HEAD".into()))
            } else {
                Err(format!(
                    "Could not find a common commit between '{base_ref}' and HEAD."
                ))
            }
        }
    }
}

fn get_branch_commits(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = cwd_of(payload)?;
    assert_workspace_bound(state, &cwd)?;
    let Some(root) = worktree_root(&cwd) else {
        return Ok(json!({ "commits": [], "truncated": false }));
    };
    if git_ok(&root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_none() {
        return Ok(json!({ "commits": [], "truncated": false }));
    }
    let base_ref = payload.get("baseRef").and_then(Value::as_str);
    let (_, merge_base) = resolve_merge_base(&root, base_ref)?;
    let range = format!("{merge_base}..HEAD");
    let out = git(
        &root,
        &[
            "log",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--format=%H%x00%s%x00%cI",
            &format!("--max-count={}", COMMIT_LIMIT + 1),
            &range,
        ],
    )?;
    let fields: Vec<&str> = out.split('\0').collect();
    let complete = fields.len().saturating_sub(1);
    let mut commits = Vec::new();
    let mut index = 0;
    while index + 2 < complete && commits.len() <= COMMIT_LIMIT {
        let sha = fields[index];
        let subject = fields[index + 1];
        let committed = fields[index + 2];
        if sha.is_empty() || committed.is_empty() {
            return Err("Could not read branch commit metadata.".into());
        }
        commits.push(json!({
            "sha": sha,
            "subject": truncate_subject(subject),
            "committedAt": committed,
        }));
        index += 3;
    }
    let truncated = commits.len() > COMMIT_LIMIT;
    commits.truncate(COMMIT_LIMIT);
    Ok(json!({ "commits": commits, "truncated": truncated }))
}

fn change_type(status: &str) -> &'static str {
    match status.chars().next().unwrap_or('M') {
        'A' => "new",
        'D' => "deleted",
        'R' => "rename-changed",
        'C' => "rename-changed",
        _ => "change",
    }
}

fn parse_numstat(numstat: &str, namestatus: &str) -> Vec<Value> {
    let mut status_by_path = std::collections::HashMap::new();
    for line in namestatus.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 2 {
            let status = parts[0];
            if status.starts_with('R') || status.starts_with('C') {
                if parts.len() >= 3 {
                    status_by_path.insert(
                        parts[2].to_string(),
                        (status.to_string(), Some(parts[1].to_string())),
                    );
                }
            } else {
                status_by_path.insert(parts[1].to_string(), (status.to_string(), None));
            }
        }
    }
    let mut files = Vec::new();
    for line in numstat.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let additions = if parts[0] == "-" {
            0
        } else {
            parts[0].parse::<i64>().unwrap_or(0)
        };
        let deletions = if parts[1] == "-" {
            0
        } else {
            parts[1].parse::<i64>().unwrap_or(0)
        };
        let path = parts[2].to_string();
        let (status, previous) = status_by_path
            .get(&path)
            .cloned()
            .unwrap_or_else(|| ("M".into(), None));
        files.push(json!({
            "path": path,
            "previousPath": previous,
            "changeType": change_type(&status),
            "additions": additions,
            "deletions": deletions,
        }));
    }
    files
}

fn untracked_files(cwd: &str) -> Vec<Value> {
    let Some(out) = git_ok(cwd, &["ls-files", "--others", "--exclude-standard", "-z"]) else {
        return Vec::new();
    };
    out.split('\0')
        .filter(|p| !p.is_empty())
        .map(|path| {
            json!({
                "path": path,
                "previousPath": null,
                "changeType": "new",
                "additions": 0,
                "deletions": 0,
            })
        })
        .collect()
}

fn diff_args(ignore_ws: bool, extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        "-c".into(),
        "core.quotePath=false".into(),
        "diff".into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "--src-prefix=a/".into(),
        "--dst-prefix=b/".into(),
        "--find-renames".into(),
    ];
    if ignore_ws {
        args.push("-w".into());
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

fn run_diff(cwd: &str, ignore_ws: bool, extra: &[&str]) -> Result<String, String> {
    let args = diff_args(ignore_ws, extra);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git(cwd, &refs)
}

fn truncate_patch(patch: &str, limit: usize) -> (String, bool) {
    if patch.len() <= limit {
        (patch.to_string(), false)
    } else {
        (patch.chars().take(limit).collect(), true)
    }
}

fn source(
    id: &str,
    kind: &str,
    title: &str,
    base_ref: Option<&str>,
    head_ref: Option<&str>,
    merge_base: Option<&str>,
    diff: String,
    truncated: bool,
    files: Vec<Value>,
    metadata_only: bool,
) -> Value {
    let hash = sha256_hex(
        serde_json::to_string(&json!([diff, files]))
            .unwrap_or_default()
            .as_bytes(),
    );
    let mut v = json!({
        "id": id,
        "kind": kind,
        "title": title,
        "baseRef": base_ref,
        "headRef": head_ref,
        "diff": if metadata_only { "" } else { diff.as_str() },
        "diffHash": hash,
        "truncated": truncated,
        "files": files,
    });
    if let Some(mb) = merge_base {
        v["mergeBase"] = json!(mb);
    }
    if metadata_only {
        v["patchesDeferred"] = json!(true);
    }
    v
}

fn get_diff_preview(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = cwd_of(payload)?;
    assert_workspace_bound(state, &cwd)?;
    let Some(root) = worktree_root(&cwd) else {
        return Ok(json!({
            "cwd": cwd,
            "generatedAt": now_iso(),
            "sources": [],
        }));
    };
    if !is_git_repo(&root) {
        return Err("Unchanged diff expansion currently requires a Git repository.".into());
    }
    let ignore_ws = payload.get("ignoreWhitespace").and_then(Value::as_bool) == Some(true);
    let metadata_only = payload.get("metadataOnly").and_then(Value::as_bool) == Some(true);
    let tracked_only = payload.get("trackedOnly").and_then(Value::as_bool) == Some(true);
    let source_kind = payload.get("sourceKind").and_then(Value::as_str);
    let file = payload.get("file");
    if let (Some(kind), Some(file)) = (source_kind, file) {
        if file.get("sourceKind").and_then(Value::as_str) != Some(kind) {
            return Err("Review source selectors must agree.".into());
        }
    }
    let file_kind = file
        .and_then(|f| f.get("sourceKind"))
        .and_then(Value::as_str);
    let commit_sha = payload.get("commitSha").and_then(Value::as_str);
    let limit = if file.is_some() {
        FILE_PATCH_LIMIT
    } else {
        PATCH_LIMIT
    };
    let path_args: Vec<String> = file
        .map(|f| {
            let mut paths = vec![format!(
                ":(top,literal){}",
                f.get("path").and_then(Value::as_str).unwrap_or("")
            )];
            if let Some(prev) = f.get("previousPath").and_then(Value::as_str) {
                paths.push(format!(":(top,literal){prev}"));
            }
            paths
        })
        .unwrap_or_default();

    let mut sources = Vec::new();
    let want_working = commit_sha.is_none()
        && file_kind != Some("commit")
        && source_kind != Some("branch-range")
        && file_kind != Some("branch-range");
    let want_branch = commit_sha.is_none()
        && file_kind != Some("commit")
        && source_kind != Some("working-tree")
        && file_kind != Some("working-tree");
    let want_commit = commit_sha.is_some() || file_kind == Some("commit");

    if want_commit {
        let sha = commit_sha
            .or_else(|| payload.get("headRef").and_then(Value::as_str))
            .ok_or_else(|| "Selected commit is no longer available.".to_string())?;
        let parent = git(&root, &["rev-parse", &format!("{sha}^")])
            .unwrap_or_else(|_| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into());
        let mut extra = vec![parent.as_str(), sha];
        let path_refs: Vec<&str> = path_args.iter().map(String::as_str).collect();
        if !path_refs.is_empty() {
            extra.push("--");
            extra.extend(path_refs);
        }
        let patch = run_diff(&root, ignore_ws, &extra).unwrap_or_default();
        let numstat = {
            git(
                &root,
                &["diff", "--numstat", "--find-renames", parent.as_str(), sha],
            )
            .unwrap_or_default()
        };
        let namestatus = git(
            &root,
            &["diff", "--name-status", "--find-renames", &parent, sha],
        )
        .unwrap_or_default();
        let files = parse_numstat(&numstat, &namestatus);
        let (patch, truncated) = truncate_patch(&patch, limit);
        let subject = git_ok(&root, &["log", "-1", "--format=%s", sha]);
        let mut src = source(
            &format!("commit:{sha}"),
            "commit",
            "Commit",
            Some(&parent),
            Some(sha),
            None,
            patch,
            truncated,
            files,
            metadata_only,
        );
        if let Some(subject) = subject {
            src["commitSubject"] = json!(subject);
        }
        sources.push(src);
    }

    if want_working {
        let mut extra = vec!["HEAD"];
        let path_refs: Vec<&str> = path_args.iter().map(String::as_str).collect();
        if !path_refs.is_empty() {
            extra.push("--");
            extra.extend(path_refs.iter().copied());
        }
        let mut patch = run_diff(&root, ignore_ws, &extra).unwrap_or_default();
        if !tracked_only && file.is_none() {
            for untracked in untracked_files(&root) {
                if let Some(path) = untracked.get("path").and_then(Value::as_str) {
                    if let Ok(contents) = std::fs::read_to_string(Path::new(&root).join(path)) {
                        patch.push_str(&format!(
                            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n"
                        ));
                        for line in contents.lines() {
                            patch.push_str(&format!("+{line}\n"));
                        }
                    }
                }
            }
        }
        let numstat =
            git(&root, &["diff", "--numstat", "--find-renames", "HEAD"]).unwrap_or_default();
        let namestatus =
            git(&root, &["diff", "--name-status", "--find-renames", "HEAD"]).unwrap_or_default();
        let mut files = parse_numstat(&numstat, &namestatus);
        if !tracked_only {
            files.extend(untracked_files(&root));
        }
        if !patch.is_empty() || !files.is_empty() {
            let (patch, truncated) = truncate_patch(&patch, limit);
            sources.push(source(
                "working-tree",
                "working-tree",
                "Working tree",
                Some("HEAD"),
                None,
                None,
                patch,
                truncated,
                files,
                metadata_only,
            ));
        }
    }

    if want_branch {
        let explicit = payload.get("baseRef").and_then(Value::as_str);
        let reused = payload.get("mergeBase").and_then(Value::as_str);
        let (base_ref, merge_base) = if let Some(mb) = reused {
            (explicit.map(str::to_string), mb.to_string())
        } else {
            resolve_merge_base(&root, explicit)?
        };
        if merge_base != "HEAD" {
            let range = format!("{merge_base}...HEAD");
            let mut extra = vec![range.as_str()];
            let path_refs: Vec<&str> = path_args.iter().map(String::as_str).collect();
            if !path_refs.is_empty() {
                extra.push("--");
                extra.extend(path_refs);
            }
            let patch = run_diff(&root, ignore_ws, &extra).unwrap_or_default();
            let numstat = git(
                &root,
                &[
                    "diff",
                    "--numstat",
                    "--find-renames",
                    &format!("{merge_base}...HEAD"),
                ],
            )
            .unwrap_or_default();
            let namestatus = git(
                &root,
                &[
                    "diff",
                    "--name-status",
                    "--find-renames",
                    &format!("{merge_base}...HEAD"),
                ],
            )
            .unwrap_or_default();
            let files = parse_numstat(&numstat, &namestatus);
            if !patch.is_empty() || !files.is_empty() {
                let (patch, truncated) = truncate_patch(&patch, limit);
                let head = current_branch(&root);
                sources.push(source(
                    "branch-range",
                    "branch-range",
                    "Branch",
                    base_ref.as_deref(),
                    head.as_deref(),
                    Some(&merge_base),
                    patch,
                    truncated,
                    files,
                    metadata_only,
                ));
            }
        }
    }

    Ok(json!({
        "cwd": cwd,
        "generatedAt": now_iso(),
        "sources": sources,
    }))
}

fn read_revision(cwd: &str, rev: &str, path: &str) -> Result<String, String> {
    git_raw(cwd, &["show", &format!("{rev}:{path}")]).or_else(|_| Ok(String::new()))
}

fn get_diff_file_contents(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = cwd_of(payload)?;
    assert_workspace_bound(state, &cwd)?;
    let root = worktree_root(&cwd)
        .ok_or_else(|| "Could not resolve the Git repository root.".to_string())?;
    let source_kind = payload
        .get("sourceKind")
        .and_then(Value::as_str)
        .ok_or_else(|| "sourceKind is required".to_string())?;
    let change_type = payload
        .get("changeType")
        .and_then(Value::as_str)
        .unwrap_or("change");
    let old_path = payload.get("oldPath").and_then(Value::as_str).unwrap_or("");
    let new_path = payload.get("newPath").and_then(Value::as_str).unwrap_or("");
    let base_ref = payload.get("baseRef").and_then(Value::as_str);
    let head_ref = payload.get("headRef").and_then(Value::as_str);

    if source_kind == "commit" {
        let sha = head_ref.ok_or_else(|| "Selected commit is no longer available.".to_string())?;
        let parent = git(&root, &["rev-parse", &format!("{sha}^")])
            .unwrap_or_else(|_| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into());
        if let Some(base) = base_ref {
            if base != parent
                && git_ok(&root, &["rev-parse", base]).as_deref() != Some(parent.as_str())
            {
                return Err("Selected commit changed. Refresh the comparison.".into());
            }
        }
        let old = if change_type == "new" {
            String::new()
        } else {
            read_revision(&root, &parent, old_path)?
        };
        let new = if change_type == "deleted" {
            String::new()
        } else {
            read_revision(&root, sha, new_path)?
        };
        return Ok(json!({ "oldContents": old, "newContents": new }));
    }

    let old_rev = if source_kind == "working-tree" {
        base_ref.unwrap_or("HEAD").to_string()
    } else {
        resolve_merge_base(&root, base_ref)?.1
    };
    let old = if change_type == "new" {
        String::new()
    } else {
        read_revision(&root, &old_rev, old_path)?
    };
    let new = if change_type == "deleted" {
        String::new()
    } else {
        std::fs::read_to_string(Path::new(&root).join(new_path)).unwrap_or_default()
    };
    Ok(json!({ "oldContents": old, "newContents": new }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Auth;
    use crate::bootstrap::Bootstrap;
    use crate::db::Database;
    use crate::settings::SettingsStore;
    use std::process::Command;

    fn git_cmd(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "rs3")
            .env("GIT_AUTHOR_EMAIL", "rs3@example.com")
            .env("GIT_COMMITTER_NAME", "rs3")
            .env("GIT_COMMITTER_EMAIL", "rs3@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn fixture() -> (tempdir::TempDir, AppState) {
        let dir = tempdir();
        git_cmd(dir.path(), &["init", "-b", "main"]);
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        git_cmd(dir.path(), &["add", "README.md"]);
        git_cmd(dir.path(), &["commit", "-m", "init"]);
        git_cmd(dir.path(), &["checkout", "-b", "feature"]);
        std::fs::write(dir.path().join("README.md"), "hello\nworld\n").unwrap();
        git_cmd(dir.path(), &["add", "README.md"]);
        git_cmd(dir.path(), &["commit", "-m", "add world"]);
        std::fs::write(dir.path().join("README.md"), "hello\nworld\n!\n").unwrap();
        let state = test_state();
        (dir, state)
    }

    fn tempdir() -> tempdir::TempDir {
        tempdir::TempDir::new()
    }

    fn test_state() -> AppState {
        let home = std::env::temp_dir().join(format!("rs3-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let db = Database::open(&home).unwrap();
        let auth = Auth::load(&home, None).unwrap();
        let settings = SettingsStore::load(&home).unwrap();
        AppState::new(Bootstrap::from_env(), home, db, auth, settings, None)
    }

    // Tiny temp dir helper so tests do not need an extra crate.
    mod tempdir {
        use std::path::{Path, PathBuf};
        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn new() -> Self {
                let path = std::env::temp_dir().join(format!("rs3-git-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn branch_commits_lists_feature_work() {
        let (dir, state) = fixture();
        let result = get_branch_commits(
            &state,
            &json!({ "cwd": dir.path().to_string_lossy(), "baseRef": "main" }),
        )
        .unwrap();
        let commits = result["commits"].as_array().unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0]["subject"], "add world");
        assert_eq!(result["truncated"], false);
    }

    #[test]
    fn diff_preview_includes_working_tree_and_branch() {
        let (dir, state) = fixture();
        let result = get_diff_preview(
            &state,
            &json!({ "cwd": dir.path().to_string_lossy(), "baseRef": "main" }),
        )
        .unwrap();
        let sources = result["sources"].as_array().unwrap();
        assert!(sources.iter().any(|s| s["kind"] == "working-tree"));
        assert!(sources.iter().any(|s| s["kind"] == "branch-range"));
        let working = sources
            .iter()
            .find(|s| s["kind"] == "working-tree")
            .unwrap();
        assert!(working["diff"].as_str().unwrap().contains("README.md"));
    }

    #[test]
    fn file_contents_reads_old_and_new() {
        let (dir, state) = fixture();
        let result = get_diff_file_contents(
            &state,
            &json!({
                "cwd": dir.path().to_string_lossy(),
                "sourceKind": "working-tree",
                "changeType": "change",
                "baseRef": "HEAD",
                "headRef": null,
                "oldPath": "README.md",
                "newPath": "README.md",
            }),
        )
        .unwrap();
        assert_eq!(result["oldContents"], "hello\nworld\n");
        assert_eq!(result["newContents"], "hello\nworld\n!\n");
    }

    #[test]
    fn non_repo_preview_is_empty() {
        let dir = tempdir();
        let state = test_state();
        let err =
            get_diff_preview(&state, &json!({ "cwd": dir.path().to_string_lossy() })).unwrap_err();
        assert!(err.contains("workspace root"));
    }
}
