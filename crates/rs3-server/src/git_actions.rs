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

struct WriterSettings {
    selection: Value,
    style_mode: String,
    custom_instructions: String,
}

fn project_id_for(state: &AppState, payload: &Value, cwd: &str) -> Option<String> {
    payload
        .get("threadId")
        .and_then(Value::as_str)
        .and_then(|thread| state.db.thread_projection(thread))
        .and_then(|projection| {
            projection["thread"]["projectId"]
                .as_str()
                .map(str::to_owned)
        })
        .or_else(|| {
            payload
                .get("projectId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| state.db.project_id_by_root(cwd))
}

fn project_settings(state: &AppState, payload: &Value, cwd: &str) -> Value {
    let settings = state.settings.current();
    let overrides = &settings["projectSettingsOverrides"];
    if !overrides.is_object() || overrides.as_object().is_some_and(|o| o.is_empty()) {
        return settings;
    }
    let thread_project = payload
        .get("threadId")
        .and_then(Value::as_str)
        .and_then(|thread| state.db.thread_projection(thread))
        .and_then(|projection| {
            projection["thread"]["projectId"]
                .as_str()
                .map(str::to_owned)
        });
    let project = thread_project
        .or_else(|| {
            payload
                .get("projectId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| state.db.project_id_by_root(cwd));
    let mut merged = settings.clone();
    if let Some(project) = project {
        if let (Some(target), Some(over)) = (
            merged.as_object_mut(),
            overrides.get(&project).and_then(Value::as_object),
        ) {
            for (key, value) in over {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    merged
}

fn writer_settings(state: &AppState, payload: &Value, cwd: &str) -> WriterSettings {
    let settings = project_settings(state, payload, cwd);
    let selection = match settings.get("sourceControlWriterModelSelection") {
        Some(value) if !value.is_null() => value.clone(),
        _ => settings["textGenerationModelSelection"].clone(),
    };
    let style = &settings["sourceControlWritingStyle"];
    let (style_mode, custom_instructions) = if let Some(mode) = style.as_str() {
        (mode.to_owned(), String::new())
    } else {
        (
            style["mode"]
                .as_str()
                .unwrap_or("repo_conventions")
                .to_owned(),
            style["customInstructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    };
    WriterSettings {
        selection,
        style_mode,
        custom_instructions,
    }
}

fn read_repository_instructions(cwd: &str, name: &str) -> String {
    let root = vcs::run_git(cwd, &["rev-parse", "--show-toplevel"]);
    let base = if root.ok && !root.stdout.trim().is_empty() {
        std::path::PathBuf::from(root.stdout.trim())
    } else {
        std::path::PathBuf::from(cwd)
    };
    std::fs::read_to_string(base.join(name))
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// Commit and change-request writing instructions for the configured style.
fn style_policy(
    state: &AppState,
    writer: &WriterSettings,
    cwd: &str,
) -> (Option<String>, Option<String>, String) {
    match writer.style_mode.as_str() {
        "conventional_commits" => (
            Some("Use Conventional Commits when generating commit subjects. Prefer the narrowest accurate type and include a scope only when it is obvious from the diff. Start the description after the colon with a lowercase word, never a proper noun or acronym, because commitlint rejects a capitalized description.".into()),
            Some("Keep the change request title concise. When the listed commits use Conventional Commits, write the title as a Conventional Commit subject too, for example 'feat(web): add a recorder', with the narrowest accurate type, a scope only when obvious, and a lowercase description. Otherwise do not force Conventional Commit syntax into the title.".into()),
            "conventional_commits".into(),
        ),
        "custom" => {
            let custom = writer.custom_instructions.trim();
            let value = (!custom.is_empty()).then(|| custom.to_owned());
            (value.clone(), value, "custom".into())
        }
        "default" => (None, None, "default".into()),
        _ => {
            let log = vcs::run_git(cwd, &["log", "-n", "30", "--format=%s", "--no-color"]);
            let subjects: Vec<String> = log
                .stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| format!("- {line}"))
                .collect();
            let agents = read_repository_instructions(cwd, "AGENTS.md");
            let claude_writer = writer.selection["instanceId"].as_str() == Some("claudeAgent")
                || writer.selection["instanceId"]
                    .as_str()
                    .and_then(|id| crate::orchestration::provider_driver(state, id))
                    == Some("claudeAgent");
            let claude = if claude_writer {
                read_repository_instructions(cwd, "CLAUDE.md")
            } else {
                String::new()
            };
            let mut examples = Vec::new();
            if log.ok && !subjects.is_empty() {
                examples.push(format!(
                    "Recent commit subjects from this repository:\n{}",
                    subjects.join("\n")
                ));
            }
            if !agents.is_empty() {
                examples.push(format!("Local AGENTS.md:\n{agents}"));
            }
            if !claude.is_empty() && claude != agents {
                examples.push(format!("Local CLAUDE.md:\n{claude}"));
            }
            let examples = examples.join("\n\n");
            let with_examples = |base: &str| {
                if examples.is_empty() {
                    base.to_owned()
                } else {
                    format!("{base}\n\n{examples}")
                }
            };
            (
                Some(with_examples(
                    "Follow the repository's established commit message style when examples are available.",
                )),
                Some(with_examples(
                    "Follow the repository's established change request title and body style when examples are available.",
                )),
                "repo_conventions".into(),
            )
        }
    }
}

fn parse_custom_commit_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return None;
    }
    let mut lines = normalized.split('\n');
    let subject = lines.next().unwrap_or_default().trim().to_owned();
    if subject.is_empty() {
        return None;
    }
    let rest = lines.collect::<Vec<_>>().join("\n");
    let mut body = rest.as_str();
    loop {
        let trimmed = body.trim_start_matches([' ', '\t']);
        if let Some(next) = trimmed.strip_prefix('\n') {
            body = next;
        } else if trimmed.is_empty() && !body.is_empty() {
            body = "";
            break;
        } else {
            body = trimmed;
            break;
        }
    }
    Some((subject, body.trim_end().to_owned()))
}

fn conventional_subject(subject: &str) -> String {
    // Lowercase a capitalized description after "type(scope): ", keeping acronyms.
    let Some(colon) = subject.find(": ") else {
        return subject.to_owned();
    };
    let prefix = &subject[..colon];
    let prefix_ok = {
        let core = prefix.trim_end_matches('!');
        let (kind, scope) = match core.split_once('(') {
            Some((kind, scope)) => (kind, Some(scope)),
            None => (core, None),
        };
        !kind.is_empty()
            && kind.chars().all(|c| c.is_ascii_lowercase())
            && scope
                .is_none_or(|scope| scope.ends_with(')') && !scope[..scope.len() - 1].contains(')'))
    };
    if !prefix_ok {
        return subject.to_owned();
    }
    let description = &subject[colon + 2..];
    let mut chars = description.chars();
    let Some(first) = chars.next() else {
        return subject.to_owned();
    };
    let second = chars.next();
    if first.is_ascii_uppercase()
        && second.is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| !c.is_ascii_alphanumeric() || true)
    {
        let word_end = description
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(description.len());
        let word = &description[..word_end];
        if word.chars().skip(1).all(|c| c.is_ascii_lowercase()) {
            let mut lowered = first.to_ascii_lowercase().to_string();
            lowered.push_str(&description[first.len_utf8()..]);
            return format!("{}: {}", prefix, lowered);
        }
    }
    subject.to_owned()
}

fn sanitize_generated_subject(subject: &str, conventional: bool) -> String {
    let raw = subject
        .trim()
        .split(['\r', '\n'])
        .next()
        .unwrap_or_default()
        .trim();
    let trimmed = raw.trim_end_matches('.').trim();
    let subject = if conventional {
        conventional_subject(trimmed)
    } else {
        trimmed.to_owned()
    };
    let cut: String = subject.chars().take(72).collect();
    let cut = cut.trim_end();
    if cut.is_empty() {
        "Update project files".into()
    } else {
        cut.to_owned()
    }
}

fn staged_context(cwd: &str) -> (String, String) {
    let summary = vcs::run_git(
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--cached",
            "--name-status",
        ],
    )
    .stdout
    .trim()
    .to_owned();
    let patch = vcs::run_git(
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--cached",
            "--patch",
            "--minimal",
        ],
    )
    .stdout;
    (summary, patch)
}

fn working_tree_context(cwd: &str) -> (String, String) {
    let summary = vcs::run_git(cwd, &["-c", "diff.relative=false", "status", "--porcelain"])
        .stdout
        .trim()
        .to_owned();
    let mut patch = vcs::run_git(
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "HEAD",
            "--patch",
            "--minimal",
        ],
    )
    .stdout;
    let untracked = vcs::run_git(cwd, &["ls-files", "--others", "--exclude-standard"]).stdout;
    for file in untracked.lines().filter(|line| !line.trim().is_empty()) {
        let added = vcs::run_git(
            cwd,
            &["diff", "--no-color", "--no-index", "--", "/dev/null", file],
        )
        .stdout;
        patch.push_str(&added);
    }
    (summary, patch)
}

fn resolve_auto_feature_branch_name(cwd: &str, preferred: &str) -> String {
    let preferred = preferred.trim();
    let base = crate::text_generation::sanitize_feature_branch_name(if preferred.is_empty() {
        "feature/update"
    } else {
        preferred
    });
    let list = vcs::run_git(
        cwd,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .stdout;
    let existing: Vec<String> = list
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| !line.is_empty())
        .collect();
    let parts: Vec<&str> = base.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let base = if resolved.is_empty() {
            (*part).to_owned()
        } else {
            format!("{resolved}/{part}")
        };
        let mut candidate = base.clone();
        let mut suffix = 2;
        while existing.contains(&candidate)
            || (index == parts.len() - 1
                && existing
                    .iter()
                    .any(|name| name.starts_with(&format!("{candidate}/"))))
        {
            candidate = format!("{base}-{suffix}");
            suffix += 1;
        }
        resolved = candidate;
    }
    resolved
}

struct CommitSuggestion {
    subject: String,
    body: String,
    branch: Option<String>,
}

/// Resolves the commit message (and feature branch fragment) for a commit:
/// a user-supplied message is used as written, otherwise the configured
/// text generation model writes one, as the TypeScript GitManager does.
async fn resolve_commit_suggestion(
    state: &AppState,
    payload: &Value,
    cwd: &str,
    branch: Option<&str>,
    include_branch: bool,
    staged: bool,
) -> Result<Option<CommitSuggestion>, String> {
    let custom = parse_custom_commit_message(payload_str(payload, "commitMessage"));
    let (summary, patch) = if staged {
        staged_context(cwd)
    } else {
        working_tree_context(cwd)
    };
    if summary.is_empty() {
        let merge = vcs::run_git(cwd, &["rev-parse", "--git-path", "MERGE_HEAD"]);
        let merging = merge.ok && std::path::Path::new(cwd).join(merge.stdout.trim()).exists();
        if !merging {
            return Ok(None);
        }
    }
    if let Some((subject, body)) = custom {
        return Ok(Some(CommitSuggestion {
            branch: include_branch
                .then(|| crate::text_generation::sanitize_feature_branch_name(&subject)),
            subject,
            body,
        }));
    }
    let writer = writer_settings(state, payload, cwd);
    let (commit_instructions, _, kind) = style_policy(state, &writer, cwd);
    let generated = crate::text_generation::generate_commit_message(
        state,
        &writer.selection,
        cwd,
        branch,
        &summary,
        &patch,
        include_branch,
        commit_instructions.as_deref(),
        project_id_for(state, payload, cwd).as_deref(),
    )
    .await
    .map_err(|detail| format!("Could not generate a commit message: {detail}"))?;
    Ok(Some(CommitSuggestion {
        subject: sanitize_generated_subject(&generated.subject, kind == "conventional_commits"),
        body: generated.body,
        branch: generated.branch,
    }))
}

fn thread_reference(state: &AppState, thread_id: &str) -> Option<String> {
    let projection = state.db.thread_projection(thread_id)?;
    let mut lines = Vec::new();
    for row in crate::orchestration::list(&projection, "visibleTurnItems") {
        let item = &row["item"];
        let role = match item["type"].as_str() {
            Some("user_message") => "User",
            Some("assistant_message") => "Assistant",
            _ => continue,
        };
        if let Some(text) = item["text"].as_str().filter(|text| !text.trim().is_empty()) {
            lines.push(format!("{role}: {text}"));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(format!(
            "Digest of the thread that made this change, oldest first.\n{}",
            lines.join("\n\n")
        ))
    }
}

fn change_request_template(cwd: &str, base_ref: &str) -> Option<String> {
    for name in [
        ".github/pull_request_template.md",
        ".github/PULL_REQUEST_TEMPLATE.md",
        "pull_request_template.md",
        "docs/pull_request_template.md",
        "PULL_REQUEST_TEMPLATE.md",
    ] {
        let shown = vcs::run_git(cwd, &["show", &format!("{base_ref}:{name}")]);
        if shown.ok && !shown.stdout.trim().is_empty() {
            return Some(shown.stdout);
        }
    }
    None
}

/// Generates the pull request title and body with the configured writer model.
async fn generate_pr_text(
    state: &AppState,
    payload: &Value,
    cwd: &str,
    head_branch: &str,
) -> Result<(String, String), String> {
    let base = default_branch(cwd).unwrap_or_else(|| "main".into());
    let remote_base = format!("origin/{base}");
    let base_ref = if vcs::run_git(cwd, &["rev-parse", "--verify", "--quiet", &remote_base]).ok {
        remote_base
    } else {
        base.clone()
    };
    let commit_summary = vcs::run_git(
        cwd,
        &[
            "log",
            "--oneline",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--end-of-options",
            &format!("{base_ref}..HEAD"),
        ],
    )
    .stdout;
    let diff_summary = vcs::run_git(
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--stat",
            "--no-color",
            "--end-of-options",
            &format!("{base_ref}...HEAD"),
        ],
    )
    .stdout;
    let diff_patch = vcs::run_git(
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--end-of-options",
            &format!("{base_ref}...HEAD"),
        ],
    )
    .stdout;
    let writer = writer_settings(state, payload, cwd);
    let (_, change_request_instructions, kind) = style_policy(state, &writer, cwd);
    let settings = project_settings(state, payload, cwd);
    let follow_templates = settings["sourceControlWritingStyle"]["followChangeRequestTemplates"]
        .as_bool()
        .unwrap_or(true);
    let template = if follow_templates {
        change_request_template(cwd, &base_ref)
    } else {
        None
    };
    let thread_context = payload
        .get("threadId")
        .and_then(Value::as_str)
        .and_then(|thread| thread_reference(state, thread));
    crate::text_generation::generate_pr_content(
        state,
        &writer.selection,
        cwd,
        &crate::text_generation::PrContentInput {
            base_branch: &base,
            head_branch,
            commit_summary: commit_summary.trim(),
            diff_summary: diff_summary.trim(),
            diff_patch: &diff_patch,
            change_request_template: template.as_deref(),
            thread_context: thread_context.as_deref(),
            policy_kind: Some(&kind),
            change_request_instructions: change_request_instructions.as_deref(),
        },
        project_id_for(state, payload, cwd).as_deref(),
    )
    .await
    .map_err(|detail| format!("Could not generate pull request content: {detail}"))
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

pub async fn run_stacked_action(
    state: Option<&AppState>,
    payload: &Value,
) -> (Vec<Value>, Result<Value, String>) {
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
    let mut suggestion: Option<CommitSuggestion> = None;
    let mut branch_step = json!({ "status": "skipped_not_requested" });
    if feature_branch {
        emit(
            &mut events,
            payload,
            json!({ "kind": "phase_started", "phase": "branch", "label": "Preparing feature branch..." }),
        );
        let custom = parse_custom_commit_message(payload_str(payload, "commitMessage"));
        suggestion = None;
        let preferred = if let Some((subject, _)) = &custom {
            crate::text_generation::sanitize_feature_branch_name(subject)
        } else if let Some(state) = state {
            match resolve_commit_suggestion(
                state,
                payload,
                &cwd,
                initial_branch.as_deref(),
                true,
                false,
            )
            .await
            {
                Ok(Some(found)) => {
                    let preferred = found.branch.clone().unwrap_or_else(|| {
                        crate::text_generation::sanitize_feature_branch_name(&found.subject)
                    });
                    suggestion = Some(found);
                    preferred
                }
                Ok(None) => {
                    let err =
                        "Cannot create a feature branch because there are no changes to commit."
                            .to_string();
                    emit(
                        &mut events,
                        payload,
                        json!({ "kind": "action_failed", "phase": "branch", "message": err }),
                    );
                    return (events, Err(err));
                }
                Err(err) => {
                    emit(
                        &mut events,
                        payload,
                        json!({ "kind": "action_failed", "phase": "branch", "message": err }),
                    );
                    return (events, Err(err));
                }
            }
        } else {
            "t3code-work".to_string()
        };
        let branch_name = if state.is_some() || custom.is_some() {
            resolve_auto_feature_branch_name(&cwd, &preferred)
        } else {
            format!("t3code/{preferred}")
        };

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
            let message = if let Some(found) = suggestion.as_ref() {
                Ok(crate::text_generation::format_commit_message(
                    &found.subject,
                    &found.body,
                ))
            } else if let Some((subject, body)) =
                parse_custom_commit_message(payload_str(payload, "commitMessage"))
            {
                Ok(crate::text_generation::format_commit_message(
                    &subject, &body,
                ))
            } else if let Some(state) = state {
                let branch = vcs::current_branch(&cwd);
                if payload_str(payload, "commitMessage").trim().is_empty() {
                    emit(
                        &mut events,
                        payload,
                        json!({ "kind": "phase_started", "phase": "commit", "label": "Generating commit message..." }),
                    );
                }
                match resolve_commit_suggestion(
                    state,
                    payload,
                    &cwd,
                    branch.as_deref(),
                    false,
                    true,
                )
                .await
                {
                    Ok(Some(found)) => Ok(crate::text_generation::format_commit_message(
                        &found.subject,
                        &found.body,
                    )),
                    Ok(None) => Ok("Update project files".to_string()),
                    Err(err) => Err(err),
                }
            } else {
                Ok("Update files".to_string())
            };
            let message = match message {
                Ok(message) => message,
                Err(err) => {
                    emit(
                        &mut events,
                        payload,
                        json!({ "kind": "action_failed", "phase": "commit", "message": err, "createdBranch": created_branch }),
                    );
                    return (events, Err(err));
                }
            };
            let commit = vcs::run_git(&cwd, &["commit", "-m", &message]);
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
            let subject = message.lines().next().unwrap_or(&message);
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
            let branch = vcs::current_branch(&cwd).unwrap_or_default();
            let generated = if let Some(state) = state {
                emit(
                    &mut events,
                    payload,
                    json!({ "kind": "phase_started", "phase": "pr", "label": "Generating pull request content..." }),
                );
                match generate_pr_text(state, payload, &cwd, &branch).await {
                    Ok(content) => Ok(content),
                    Err(err) => Err(err),
                }
            } else {
                let title = payload
                    .get("commitMessage")
                    .and_then(Value::as_str)
                    .and_then(|m| m.lines().next())
                    .unwrap_or("Update")
                    .to_string();
                Ok((title.clone(), title))
            };
            let (title, body) = match generated {
                Ok(content) => content,
                Err(err) => {
                    emit(
                        &mut events,
                        payload,
                        json!({ "kind": "action_failed", "phase": "pr", "message": err }),
                    );
                    return (events, Err(err));
                }
            };
            let body_file =
                std::env::temp_dir().join(format!("rs3-pr-body-{}.md", uuid::Uuid::new_v4()));
            let _ = std::fs::write(&body_file, &body);
            let body_path = body_file.to_string_lossy().into_owned();
            let created = run_cmd(
                "gh",
                &cwd,
                &["pr", "create", "--title", &title, "--body-file", &body_path],
            );
            let _ = std::fs::remove_file(&body_file);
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

    #[tokio::test]
    async fn commit_stacked_action_creates_commit() {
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
        let (events, result) = run_stacked_action(
            None,
            &json!({
                "actionId": "a1",
                "cwd": cwd,
                "action": "commit",
                "commitMessage": "Change readme",
            }),
        )
        .await;
        let result = result.unwrap();
        assert_eq!(result["commit"]["status"], "created");
        assert!(events.iter().any(|e| e["kind"] == "action_started"));
        assert!(events.iter().any(|e| e["kind"] == "action_finished"));
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Picks a free local branch name for a generated worktree branch without
/// adding a feature/ prefix, suffixing -2, -3 and so on when taken.
pub(crate) fn available_branch_name(cwd: &str, requested: &str) -> String {
    let list = vcs::run_git(
        cwd,
        &["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"],
    )
    .stdout;
    let branches: Vec<String> = list
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| !line.is_empty())
        .collect();
    let mut blocked = branches.clone();
    for branch in &branches {
        let segments: Vec<&str> = branch.split('/').collect();
        for index in 1..segments.len() {
            blocked.push(segments[..index].join("/"));
        }
    }
    let base = requested.trim().to_owned();
    let mut candidate = base.clone();
    let mut suffix = 2;
    while blocked.contains(&candidate.to_lowercase())
        || branches
            .iter()
            .any(|name| name.starts_with(&format!("{}/", candidate.to_lowercase())))
    {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    candidate
}
