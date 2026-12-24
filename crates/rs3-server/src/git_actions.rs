//! Stacked git actions and pull-request resolve/prepare.

use crate::git_worktrees;
use crate::state::AppState;
use crate::vcs;
use serde_json::{json, Value};

fn payload_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn progress_base(payload: &Value) -> Value {
    json!({
        "actionId": payload_str(payload, "actionId"),
        "cwd": payload_str(payload, "cwd"),
        "action": payload_str(payload, "action"),
    })
}

fn emit(events: &mut Vec<Value>, payload: &Value, extra: Value) {
    let mut event = progress_base(payload);
    if let (Some(dst), Some(src)) = (event.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    events.push(event);
}

fn wants_commit(action: &str) -> bool {
    matches!(action, "commit" | "commit_push" | "commit_push_pr")
}

fn wants_push(action: &str) -> bool {
    matches!(action, "push" | "commit_push" | "commit_push_pr")
}

fn wants_pr(action: &str) -> bool {
    matches!(action, "create_pr" | "commit_push_pr")
}

fn default_branch(cwd: &str) -> Option<String> {
    vcs::run_git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .ok
    .then(|| {
        vcs::run_git(
            cwd,
            &[
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD",
            ],
        )
        .stdout
        .trim_start_matches("origin/")
        .to_string()
    })
    .or_else(|| {
        if vcs::run_git(cwd, &["show-ref", "--verify", "--quiet", "refs/heads/main"]).ok {
            Some("main".into())
        } else if vcs::run_git(
            cwd,
            &["show-ref", "--verify", "--quiet", "refs/heads/master"],
        )
        .ok
        {
            Some("master".into())
        } else {
            None
        }
    })
}

fn has_upstream(cwd: &str) -> bool {
    vcs::run_git(
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .ok
}

fn ahead_count(cwd: &str) -> i64 {
    vcs::run_git(cwd, &["rev-list", "--count", "@{upstream}..HEAD"])
        .stdout
        .parse()
        .unwrap_or(0)
}

fn create_pr_needs_push(cwd: &str) -> bool {
    !has_upstream(cwd) || ahead_count(cwd) > 0
}

fn run_cmd(program: &str, cwd: &str, args: &[&str]) -> vcs::GitOutput {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).current_dir(cwd);
    match cmd.output() {
        Ok(out) => vcs::GitOutput {
            ok: out.status.success(),
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
        },
        Err(e) => vcs::GitOutput {
            ok: false,
            code: 1,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

fn gh_json(cwd: &str, args: &[&str]) -> Result<Value, String> {
    let out = run_cmd("gh", cwd, args);
    if !out.ok {
        return Err(format!(
            "GitHub CLI failed: {}",
            vcs::redact_credentials(&out.stderr)
        ));
    }
    serde_json::from_str(&out.stdout).map_err(|e| format!("invalid gh JSON: {e}"))
}

fn normalize_pr_reference(reference: &str) -> String {
    let trimmed = reference.trim();
    trimmed.strip_prefix('#').unwrap_or(trimmed).to_string()
}

fn resolved_from_gh(value: &Value) -> Result<Value, String> {
    let number = value
        .get("number")
        .and_then(Value::as_u64)
        .ok_or("pull request number missing")?;
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Pull request");
    let url = value.get("url").and_then(Value::as_str).unwrap_or("");
    let base = value
        .get("baseRefName")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let head = value
        .get("headRefName")
        .and_then(Value::as_str)
        .unwrap_or("HEAD");
    let state = match value.get("state").and_then(Value::as_str).unwrap_or("OPEN") {
        "MERGED" | "merged" => "merged",
        "CLOSED" | "closed" => "closed",
        _ => "open",
    };
    Ok(json!({
        "number": number,
        "title": title,
        "url": url,
        "baseBranch": base,
        "headBranch": head,
        "state": state,
    }))
}

pub fn resolve_pull_request(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd");
    let reference = normalize_pr_reference(payload_str(payload, "reference"));
    if cwd.is_empty() || reference.is_empty() {
        return Err("cwd and reference are required".into());
    }
    let value = gh_json(
        cwd,
        &[
            "pr",
            "view",
            &reference,
            "--json",
            "number,title,url,baseRefName,headRefName,state",
        ],
    )?;
    Ok(json!({ "pullRequest": resolved_from_gh(&value)? }))
}

fn toast_for(result: &Value) -> Value {
    let pr_status = result
        .pointer("/pr/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if pr_status == "created" || pr_status == "opened_existing" {
        let number = result.pointer("/pr/number").and_then(Value::as_u64);
        let title = if let Some(n) = number {
            format!(
                "{} PR #{n}",
                if pr_status == "created" {
                    "Created"
                } else {
                    "Opened"
                }
            )
        } else {
            "Created PR".into()
        };
        let mut toast = json!({
            "title": title,
            "cta": {
                "kind": "open_pr",
                "label": "View PR",
                "url": result.pointer("/pr/url").and_then(Value::as_str).unwrap_or(""),
            }
        });
        if let Some(desc) = result.pointer("/pr/title").and_then(Value::as_str) {
            toast["description"] = json!(desc);
        }
        return toast;
    }
    if result.pointer("/push/status").and_then(Value::as_str) == Some("pushed") {
        let branch = result
            .pointer("/push/upstreamBranch")
            .or_else(|| result.pointer("/push/branch"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return json!({
            "title": format!("Pushed to {branch}"),
            "cta": { "kind": "run_action", "label": "Create PR", "action": { "kind": "create_pr" } }
        });
    }
    if result.pointer("/commit/status").and_then(Value::as_str) == Some("created") {
        let sha = result
            .pointer("/commit/commitSha")
            .and_then(Value::as_str)
            .unwrap_or("");
        let short = sha.chars().take(7).collect::<String>();
        return json!({
            "title": if short.is_empty() { "Committed changes".into() } else { format!("Committed {short}") },
            "description": result.pointer("/commit/subject").cloned().unwrap_or(Value::Null),
            "cta": { "kind": "run_action", "label": "Push", "action": { "kind": "push" } }
        });
    }
    json!({ "title": "Done", "cta": { "kind": "none" } })
}

pub fn run_stacked_action(payload: &Value) -> (Vec<Value>, Result<Value, String>) {
    let mut events = Vec::new();
    let cwd = payload_str(payload, "cwd").to_string();
    let action = payload_str(payload, "action").to_string();
    if cwd.is_empty() || action.is_empty() || payload_str(payload, "actionId").is_empty() {
        return (events, Err("actionId, cwd and action are required".into()));
    }
    if !vcs::is_repo(&cwd) {
        return (
            events,
            Err(vcs::git_command_error(
                "git.runStackedAction",
                "git",
                &cwd,
                "not a git repository",
            )),
        );
    }
    let feature_branch = payload.get("featureBranch").and_then(Value::as_bool) == Some(true);
    if feature_branch && !wants_commit(&action) {
        return (
            events,
            Err("Feature-branch checkout is only supported for commit actions.".into()),
        );
    }
    let initial_branch = vcs::current_branch(&cwd);
    if let Some(expected) = payload.get("expectedBranch").and_then(Value::as_str) {
        if initial_branch.as_deref() != Some(expected) {
            return (
                events,
                Err(format!(
                    "{expected} is no longer checked out at {cwd}. Nothing was changed."
                )),
            );
        }
    }

    let mut phases = Vec::new();
    if feature_branch {
        phases.push("branch");
    }
    if wants_commit(&action) {
        phases.push("commit");
    }
    let needs_push = wants_push(&action) || (action == "create_pr" && create_pr_needs_push(&cwd));
    if needs_push {
        phases.push("push");
    }
    if wants_pr(&action) {
        phases.push("pr");
    }
    emit(
        &mut events,
        payload,
        json!({ "kind": "action_started", "phases": phases }),
    );

    let mut created_branch = None;
    let mut branch_step = json!({ "status": "skipped_not_requested" });
    if feature_branch {
        emit(
            &mut events,
            payload,
            json!({ "kind": "phase_started", "phase": "branch", "label": "Preparing feature branch..." }),
        );
        let name = payload
            .get("commitMessage")
            .and_then(Value::as_str)
            .map(|m| {
                m.lines()
                    .next()
                    .unwrap_or("work")
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect::<String>()
                    .trim_matches('-')
                    .chars()
                    .take(40)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "t3code-work".into());
        let branch_name = format!("t3code/{name}");
        if let Err(err) =
            vcs::create_ref(&json!({ "cwd": cwd, "refName": branch_name, "switchRef": true }))
        {
            emit(
                &mut events,
                payload,
                json!({ "kind": "action_failed", "phase": "branch", "message": err }),
            );
            return (events, Err(err));
        }
        created_branch = Some(branch_name.clone());
        branch_step = json!({ "status": "created", "name": branch_name });
    }

    let mut commit_step = json!({ "status": "skipped_not_requested" });
    if wants_commit(&action) {
        emit(
            &mut events,
            payload,
            json!({ "kind": "phase_started", "phase": "commit", "label": "Committing..." }),
        );
        let files = payload.get("filePaths").and_then(Value::as_array);
        if let Some(files) = files {
            for file in files {
                if let Some(path) = file.as_str() {
                    let add = vcs::run_git(&cwd, &["add", "--", path]);
                    if !add.ok {
                        let err = vcs::git_command_error(
                            "git.runStackedAction",
                            "git add",
                            &cwd,
                            &add.stderr,
                        );
                        emit(
                            &mut events,
                            payload,
                            json!({ "kind": "action_failed", "phase": "commit", "message": err, "createdBranch": created_branch }),
                        );
                        return (events, Err(err));
                    }
                }
            }
        } else {
            let add = vcs::run_git(&cwd, &["add", "-A"]);
            if !add.ok {
                let err =
                    vcs::git_command_error("git.runStackedAction", "git add", &cwd, &add.stderr);
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "action_failed", "phase": "commit", "message": err }),
                );
                return (events, Err(err));
            }
        }
        let staged = vcs::run_git(&cwd, &["diff", "--cached", "--quiet"]);
        if staged.ok {
            commit_step = json!({ "status": "skipped_no_changes" });
        } else {
            let message = payload
                .get("commitMessage")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Update files");
            let commit = vcs::run_git(&cwd, &["commit", "-m", message]);
            if !commit.ok {
                let err = vcs::git_command_error(
                    "git.runStackedAction",
                    "git commit",
                    &cwd,
                    &commit.stderr,
                );
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "action_failed", "phase": "commit", "message": err, "createdBranch": created_branch }),
                );
                return (events, Err(err));
            }
            let sha = vcs::run_git(&cwd, &["rev-parse", "HEAD"]).stdout;
            let subject = message.lines().next().unwrap_or(message);
            commit_step = json!({ "status": "created", "commitSha": sha, "subject": subject });
        }
    }

    let mut push_step = json!({ "status": "skipped_not_requested" });
    if needs_push {
        emit(
            &mut events,
            payload,
            json!({ "kind": "phase_started", "phase": "push", "label": "Pushing..." }),
        );
        let branch = vcs::current_branch(&cwd).unwrap_or_default();
        if branch.is_empty() {
            let err = "Cannot push a detached HEAD.".to_string();
            emit(
                &mut events,
                payload,
                json!({ "kind": "action_failed", "phase": "push", "message": err }),
            );
            return (events, Err(err));
        }
        if has_upstream(&cwd) && ahead_count(&cwd) == 0 {
            push_step = json!({ "status": "skipped_up_to_date", "branch": branch });
        } else {
            let push = if has_upstream(&cwd) {
                vcs::run_git(&cwd, &["push"])
            } else {
                vcs::run_git(&cwd, &["push", "-u", "origin", "HEAD"])
            };
            if !push.ok {
                let err =
                    vcs::git_command_error("git.runStackedAction", "git push", &cwd, &push.stderr);
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "action_failed", "phase": "push", "message": err, "createdBranch": created_branch }),
                );
                return (events, Err(err));
            }
            let upstream = vcs::run_git(
                &cwd,
                &[
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
            )
            .stdout;
            push_step = json!({
                "status": "pushed",
                "branch": branch,
                "upstreamBranch": upstream,
                "setUpstream": !has_upstream(&cwd) || true,
            });
        }
    }

    let mut pr_step = json!({ "status": "skipped_not_requested" });
    if wants_pr(&action) {
        emit(
            &mut events,
            payload,
            json!({ "kind": "phase_started", "phase": "pr", "label": "Preparing PR..." }),
        );
        let branch = vcs::current_branch(&cwd).unwrap_or_default();
        if let Some(base) = default_branch(&cwd) {
            if branch == base && !feature_branch {
                let err = "Cannot open a pull request from the default branch.".to_string();
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "action_failed", "phase": "pr", "message": err }),
                );
                return (events, Err(err));
            }
        }
        if let Ok(existing) = gh_json(
            &cwd,
            &[
                "pr",
                "view",
                "--json",
                "number,title,url,baseRefName,headRefName,state",
            ],
        ) {
            if existing.get("state").and_then(Value::as_str) == Some("OPEN") {
                pr_step = json!({
                    "status": "opened_existing",
                    "url": existing.get("url"),
                    "number": existing.get("number"),
                    "baseBranch": existing.get("baseRefName"),
                    "headBranch": existing.get("headRefName"),
                    "title": existing.get("title"),
                });
            }
        }
        if pr_step.get("status").and_then(Value::as_str) != Some("opened_existing") {
            emit(
                &mut events,
                payload,
                json!({ "kind": "phase_started", "phase": "pr", "label": "Creating PR..." }),
            );
            let title = payload
                .get("commitMessage")
                .and_then(Value::as_str)
                .and_then(|m| m.lines().next())
                .unwrap_or("Update");
            let created = run_cmd(
                "gh",
                &cwd,
                &["pr", "create", "--title", title, "--body", title],
            );
            if !created.ok {
                let err = format!(
                    "Could not create pull request: {}",
                    vcs::redact_credentials(&created.stderr)
                );
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "action_failed", "phase": "pr", "message": err }),
                );
                return (events, Err(err));
            }
            let url = created
                .stdout
                .lines()
                .last()
                .unwrap_or("")
                .trim()
                .to_string();
            let viewed = gh_json(
                &cwd,
                &[
                    "pr",
                    "view",
                    "--json",
                    "number,title,url,baseRefName,headRefName,state",
                ],
            )
            .unwrap_or(json!({ "url": url, "title": title }));
            pr_step = json!({
                "status": "created",
                "url": viewed.get("url").cloned().unwrap_or(json!(url)),
                "number": viewed.get("number"),
                "baseBranch": viewed.get("baseRefName"),
                "headBranch": viewed.get("headRefName"),
                "title": viewed.get("title").cloned().unwrap_or(json!(title)),
            });
        }
    }

    let mut result = json!({
        "action": action,
        "branch": branch_step,
        "commit": commit_step,
        "push": push_step,
        "pr": pr_step,
    });
    result["toast"] = toast_for(&result);
    emit(
        &mut events,
        payload,
        json!({ "kind": "action_finished", "result": result }),
    );
    (events, Ok(result))
}

pub fn prepare_pull_request_thread(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd");
    let mode = payload_str(payload, "mode");
    let resolved = resolve_pull_request(payload)?;
    let pr = resolved.get("pullRequest").cloned().unwrap_or(Value::Null);
    let head = pr
        .get("headBranch")
        .and_then(Value::as_str)
        .unwrap_or("HEAD");
    let number = pr.get("number").and_then(Value::as_u64).unwrap_or(0);
    if mode == "local" {
        let dirty = vcs::run_git(cwd, &["status", "--porcelain", "--untracked-files=no"]);
        if dirty.ok && !dirty.stdout.is_empty() {
            return Err(format!(
                "This repository has uncommitted changes. Commit or stash them before checking out pull request #{number} here, or check it out in its own folder."
            ));
        }
        let checkout = run_cmd("gh", cwd, &["pr", "checkout", &number.to_string()]);
        if !checkout.ok {
            return Err(format!(
                "Could not check out pull request #{number}: {}",
                vcs::redact_credentials(&checkout.stderr)
            ));
        }
        let branch = vcs::current_branch(cwd).unwrap_or_else(|| head.to_string());
        return Ok(json!({
            "pullRequest": pr,
            "branch": branch,
            "worktreePath": null,
            "isOnPullRequestHead": true,
        }));
    }
    if mode != "worktree" {
        return Err("mode must be local or worktree".into());
    }
    let _ = run_cmd(
        "gh",
        cwd,
        &["pr", "checkout", "--detach", &number.to_string()],
    );
    let _ = vcs::run_git(cwd, &["fetch", "origin", &format!("pull/{number}/head")]);
    let _ = vcs::switch_ref(
        &json!({ "cwd": cwd, "refName": default_branch(cwd).unwrap_or_else(|| "main".into()) }),
    );
    let created = git_worktrees::create_worktree(
        state,
        &json!({
            "cwd": cwd,
            "refName": head,
            "path": null,
        }),
    )
    .or_else(|_| {
        git_worktrees::create_worktree(
            state,
            &json!({
                "cwd": cwd,
                "refName": "FETCH_HEAD",
                "newRefName": format!("t3code/pr-{number}"),
                "path": null,
            }),
        )
    })?;
    Ok(json!({
        "pullRequest": pr,
        "branch": created.pointer("/worktree/refName").cloned().unwrap_or(json!(head)),
        "worktreePath": created.pointer("/worktree/path").cloned().unwrap_or(Value::Null),
        "isOnPullRequestHead": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn commit_stacked_action_creates_commit() {
        let dir = std::env::temp_dir().join(format!("rs3-act-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_str().unwrap();
        assert!(vcs::run_git(cwd, &["init"]).ok);
        assert!(vcs::run_git(cwd, &["config", "user.email", "test@example.com"]).ok);
        assert!(vcs::run_git(cwd, &["config", "user.name", "Test"]).ok);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        assert!(vcs::run_git(cwd, &["add", "README.md"]).ok);
        assert!(vcs::run_git(cwd, &["commit", "-m", "init"]).ok);
        fs::write(dir.join("README.md"), "changed\n").unwrap();
        let (events, result) = run_stacked_action(&json!({
            "actionId": "a1",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "Change readme",
        }));
        let result = result.unwrap();
        assert_eq!(result["commit"]["status"], "created");
        assert!(events.iter().any(|e| e["kind"] == "action_started"));
        assert!(events.iter().any(|e| e["kind"] == "action_finished"));
        let _ = fs::remove_dir_all(&dir);
    }
}
