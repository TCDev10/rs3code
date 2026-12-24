//! Git status for the Rust server, computed with the git command line.

use serde_json::{json, Value};
use std::process::Command;

fn git(cwd: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    )
}

fn empty_status(is_repo: bool) -> (Value, Value) {
    let local = json!({
        "isRepo": is_repo,
        "hasPrimaryRemote": false,
        "isDefaultRef": false,
        "refName": null,
        "hasWorkingTreeChanges": false,
        "workingTree": { "files": [], "insertions": 0, "deletions": 0 },
    });
    let remote = json!({
        "hasUpstream": false,
        "aheadCount": 0,
        "behindCount": 0,
        "pr": null,
    });
    (local, remote)
}

/// Returns (local, remote) status for a working directory.
pub fn status(cwd: &str, omit_files: bool) -> (Value, Value) {
    if !std::path::Path::new(cwd).is_dir() {
        return empty_status(false);
    }
    if git(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return empty_status(false);
    }
    let root = git(cwd, &["rev-parse", "--show-toplevel"]);
    let branch = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let ref_name = branch
        .clone()
        .or_else(|| git(cwd, &["rev-parse", "--short", "HEAD"]));
    let remotes = git(cwd, &["remote"]).unwrap_or_default();
    let has_primary_remote = remotes.lines().any(|l| !l.trim().is_empty());
    let default_branch = git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|s| s.trim_start_matches("origin/").to_string());
    let is_default = match (&branch, &default_branch) {
        (Some(b), Some(d)) => b == d,
        (Some(b), None) => b == "main" || b == "master",
        _ => false,
    };

    let mut files: Vec<Value> = Vec::new();
    let mut insertions = 0i64;
    let mut deletions = 0i64;
    let mut numstat: std::collections::HashMap<String, (i64, i64)> =
        std::collections::HashMap::new();
    for args in [
        ["diff", "--numstat", "HEAD"].as_slice(),
        ["diff", "--numstat", "--cached"].as_slice(),
    ] {
        if let Some(out) = git(cwd, args) {
            for line in out.lines() {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() >= 3 {
                    let ins = parts[0].parse::<i64>().unwrap_or(0);
                    let del = parts[1].parse::<i64>().unwrap_or(0);
                    numstat.insert(parts[2].to_string(), (ins, del));
                }
            }
        }
    }
    if let Some(out) = git(cwd, &["status", "--porcelain=v1", "--untracked-files=all"]) {
        for line in out.lines() {
            if line.len() < 4 {
                continue;
            }
            let mut path = line[3..].to_string();
            if let Some((_, to)) = path.split_once(" -> ") {
                path = to.to_string();
            }
            let path = path.trim_matches('"').to_string();
            let (ins, del) = numstat.get(&path).copied().unwrap_or((0, 0));
            insertions += ins;
            deletions += del;
            files.push(json!({ "path": path, "insertions": ins, "deletions": del }));
        }
    }
    let file_count = files.len();
    let has_changes = file_count > 0;
    let mut working_tree = json!({
        "files": if omit_files { json!([]) } else { json!(files) },
        "fileCount": file_count,
        "insertions": insertions,
        "deletions": deletions,
    });
    if omit_files {
        working_tree["filesOmitted"] = json!(true);
    }
    if let Some(root) = root {
        working_tree["rootPath"] = json!(root.replace('\\', "/"));
    }
    let local = json!({
        "isRepo": true,
        "hasPrimaryRemote": has_primary_remote,
        "isDefaultRef": is_default,
        "refName": ref_name,
        "hasWorkingTreeChanges": has_changes,
        "workingTree": working_tree,
    });

    let upstream = git(
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    );
    let (mut ahead, mut behind) = (0i64, 0i64);
    if upstream.is_some() {
        if let Some(counts) = git(
            cwd,
            &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
        ) {
            let parts: Vec<&str> = counts.split_whitespace().collect();
            if parts.len() == 2 {
                behind = parts[0].parse().unwrap_or(0);
                ahead = parts[1].parse().unwrap_or(0);
            }
        }
    }
    let remote = json!({
        "hasUpstream": upstream.is_some(),
        "aheadCount": ahead,
        "behindCount": behind,
        "pr": null,
    });
    (local, remote)
}

pub fn full_status(cwd: &str) -> Value {
    let (local, remote) = status(cwd, false);
    let mut merged = local;
    if let (Some(m), Some(r)) = (merged.as_object_mut(), remote.as_object()) {
        for (k, v) in r {
            m.insert(k.clone(), v.clone());
        }
    }
    merged
}

pub fn branch(cwd: &str) -> Value {
    if !std::path::Path::new(cwd).is_dir()
        || git(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true")
    {
        return json!({ "refName": null, "isRepo": false });
    }
    let name = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    json!({ "refName": name, "isRepo": true })
}

pub struct GitOutput {
    pub ok: bool,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_git(cwd: &str, args: &[&str]) -> GitOutput {
    run_git_env(cwd, args, &[])
}

pub fn run_git_env(cwd: &str, args: &[&str], env: &[(&str, &str)]) -> GitOutput {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) => GitOutput {
            ok: out.status.success(),
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
            stderr: String::from_utf8_lossy(&out.stderr)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        },
        Err(e) => GitOutput {
            ok: false,
            code: 1,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

pub fn git_ok(cwd: &str, args: &[&str]) -> Result<String, String> {
    let out = run_git(cwd, args);
    if out.ok {
        Ok(out.stdout)
    } else {
        Err(safe_git_detail(&out.stderr, "git command failed"))
    }
}

pub fn is_repo(cwd: &str) -> bool {
    std::path::Path::new(cwd).is_dir()
        && git(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true")
}

pub fn current_branch(cwd: &str) -> Option<String> {
    git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
}

fn safe_git_detail(stderr: &str, fallback: &str) -> String {
    let redacted = redact_credentials(stderr);
    let line = redacted
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback);
    line.chars().take(400).collect()
}

pub fn redact_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(scheme_end) = text[i..].find("://") {
            let start = i + scheme_end + 3;
            if let Some(at) = text[start..].find('@') {
                let host = start + at;
                if !text[start..host].contains('/') {
                    out.push_str(&text[i..start]);
                    out.push('@');
                    i = host + 1;
                    continue;
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn classify_git_failure(stderr: &str) -> Option<&'static str> {
    let s = stderr.to_lowercase();
    if s.contains("authentication failed") || s.contains("could not read username") {
        Some("authentication_failed")
    } else if s.contains("already exists") && s.contains("branch") {
        Some("branch_already_exists")
    } else if s.contains("already checked out") || s.contains("is already used by worktree") {
        Some("branch_checked_out_in_worktree")
    } else if s.contains("could not lock config file") {
        Some("config_locked")
    } else if s.contains("host key verification failed") {
        Some("host_key_unverified")
    } else if s.contains("not a git repository") {
        Some("not_a_repository")
    } else if s.contains("already exists") {
        Some("path_already_exists")
    } else if s.contains("non-fast-forward") || s.contains("fetch first") {
        Some("push_rejected_non_fast_forward")
    } else if s.contains("protected branch") || s.contains("pre-receive hook declined") {
        Some("push_rejected_by_remote")
    } else if s.contains("cannot lock ref") || s.contains("refusing to") {
        Some("ref_name_conflict")
    } else if s.contains("unknown revision")
        || s.contains("pathspec") && s.contains("did not match")
    {
        Some("ref_not_found")
    } else if s.contains("could not resolve host") || s.contains("unable to access") {
        Some("remote_unreachable")
    } else if s.contains("would clobber existing tag") {
        Some("tag_would_be_clobbered")
    } else {
        None
    }
}

pub fn git_command_error(operation: &str, command: &str, cwd: &str, stderr: &str) -> String {
    let detail = safe_git_detail(stderr, "git command failed");
    match classify_git_failure(stderr) {
        Some(reason) => format!("Git command failed in {operation} ({cwd}): {detail} ({reason})"),
        None => format!("Git command failed in {operation} ({cwd}): {detail} [{command}]"),
    }
}

pub fn files_digest(files: &[Value]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(
            file.get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes(),
        );
        hasher.update(b"\0");
        hasher.update(
            file.get("insertions")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string()
                .as_bytes(),
        );
        hasher.update(b"\0");
        hasher.update(
            file.get("deletions")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string()
                .as_bytes(),
        );
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

pub fn refs_digest(cwd: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let refs = git(cwd, &["show-ref", "--head"])?;
    let head = git(cwd, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(refs.as_bytes());
    hasher.update(b"\0");
    hasher.update(head.as_bytes());
    Some(format!("{:x}", hasher.finalize()))
}

pub fn enrich_status(cwd: &str, omit_files: bool) -> (Value, Value) {
    let (mut local, mut remote) = status(cwd, omit_files);
    if local.get("isRepo").and_then(Value::as_bool) != Some(true) {
        return (local, remote);
    }
    if omit_files {
        let (full_local, _) = status(cwd, false);
        if let Some(files) = full_local
            .pointer("/workingTree/files")
            .and_then(Value::as_array)
        {
            local["workingTree"]["filesDigest"] = json!(files_digest(files));
        }
    }
    if let Some(branch_changes) = branch_changes(cwd) {
        local["branchChanges"] = branch_changes;
    }
    if let Some(ahead) = ahead_of_default(cwd) {
        remote["aheadOfDefaultCount"] = json!(ahead);
    }
    if let Some(digest) = refs_digest(cwd) {
        remote["refsRevision"] = json!(
            digest
                .bytes()
                .fold(0u64, |acc, b| acc.wrapping_mul(16777619) ^ b as u64)
                % 1_000_000_007
        );
    }
    (local, remote)
}

fn branch_changes(cwd: &str) -> Option<Value> {
    let branch = current_branch(cwd)?;
    let default = git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|s| s.trim_start_matches("origin/").to_string())
    .or_else(|| {
        if git(cwd, &["show-ref", "--verify", "--quiet", "refs/heads/main"]).is_some() {
            Some("main".into())
        } else if git(
            cwd,
            &["show-ref", "--verify", "--quiet", "refs/heads/master"],
        )
        .is_some()
        {
            Some("master".into())
        } else {
            None
        }
    });
    let base = default.filter(|d| d != &branch)?;
    let merge_base = git(cwd, &["merge-base", "HEAD", &base])?;
    let mut insertions = 0i64;
    let mut deletions = 0i64;
    if let Some(out) = git(cwd, &["diff", "--numstat", &merge_base]) {
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 {
                insertions += parts[0].parse::<i64>().unwrap_or(0);
                deletions += parts[1].parse::<i64>().unwrap_or(0);
            }
        }
    }
    Some(json!({ "baseRef": base, "insertions": insertions, "deletions": deletions }))
}

fn ahead_of_default(cwd: &str) -> Option<i64> {
    let branch = current_branch(cwd)?;
    let default = git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|s| s.trim_start_matches("origin/").to_string())
    .unwrap_or_else(|| "main".into());
    if branch == default {
        return Some(0);
    }
    let count = git(cwd, &["rev-list", "--count", &format!("{default}..HEAD")])?;
    count.parse().ok()
}

pub fn refresh_status_result(cwd: &str, omit_result: bool) -> Value {
    if omit_result {
        let mut v = json!({ "omitted": true });
        if let Some(digest) = refs_digest(cwd) {
            v["refsDigest"] = json!(digest);
        }
        v
    } else {
        let (local, remote) = enrich_status(cwd, false);
        let mut merged = local;
        if let (Some(m), Some(r)) = (merged.as_object_mut(), remote.as_object()) {
            for (k, v) in r {
                m.insert(k.clone(), v.clone());
            }
        }
        if let Some(digest) = refs_digest(cwd) {
            merged["refsDigest"] = json!(digest);
        }
        merged
    }
}

pub fn pull(cwd: &str) -> Result<Value, String> {
    if !is_repo(cwd) {
        return Err(git_command_error(
            "vcs.pull",
            "git pull",
            cwd,
            "not a git repository",
        ));
    }
    let ref_name = current_branch(cwd).ok_or_else(|| {
        git_command_error("vcs.pull", "git pull", cwd, "Cannot pull a detached HEAD.")
    })?;
    let upstream = git(
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    );
    if upstream.is_none() {
        return Err(git_command_error(
            "vcs.pull",
            "git pull --ff-only",
            cwd,
            "Current branch has no upstream configured. Push with upstream first.",
        ));
    }
    let before = git(cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
    let mut out = run_git(cwd, &["pull", "--ff-only"]);
    if !out.ok
        && (out.stderr.contains("cannot lock ref") || out.stderr.contains("Unable to create"))
    {
        if let (Some(remote), Some(merge)) = (
            git(
                cwd,
                &["config", "--get", &format!("branch.{ref_name}.remote")],
            ),
            git(
                cwd,
                &["config", "--get", &format!("branch.{ref_name}.merge")],
            ),
        ) {
            out = run_git(cwd, &["pull", "--ff-only", "--", &remote, &merge]);
        }
    }
    if !out.ok {
        return Err(git_command_error(
            "vcs.pull",
            "git pull --ff-only",
            cwd,
            &out.stderr,
        ));
    }
    let after = git(cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
    Ok(json!({
        "status": if !before.is_empty() && before == after { "skipped_up_to_date" } else { "pulled" },
        "refName": ref_name,
        "upstreamRef": upstream,
    }))
}

fn ref_search_matches(name: &str, query: &str) -> bool {
    name.to_lowercase().contains(&query.to_lowercase())
}

pub fn list_refs(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    if cwd.is_empty() {
        return Err("cwd is required".into());
    }
    if !is_repo(cwd) {
        return Ok(json!({
            "refs": [],
            "isRepo": false,
            "hasPrimaryRemote": false,
            "nextCursor": null,
            "totalCount": 0,
        }));
    }
    let query = payload.get("query").and_then(Value::as_str);
    let cursor = payload.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .min(200) as usize;
    let include_matching_remote = payload
        .get("includeMatchingRemoteRefs")
        .and_then(Value::as_bool)
        == Some(true);
    let ref_kind = payload
        .get("refKind")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let current = current_branch(cwd);
    let default_branch = git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|s| s.trim_start_matches("origin/").to_string());
    let remotes = git(cwd, &["remote"]).unwrap_or_default();
    let has_primary_remote = remotes.lines().any(|l| !l.trim().is_empty());
    let worktrees = worktree_paths(cwd);
    let toplevel = git(cwd, &["rev-parse", "--show-toplevel"]);
    let prefix = git(cwd, &["rev-parse", "--show-prefix"]).unwrap_or_default();

    let mut local = Vec::new();
    if let Some(out) = git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(upstream)",
            "refs/heads",
        ],
    ) {
        for line in out.lines() {
            let mut parts = line.split('\t');
            let full = parts.next().unwrap_or("");
            let upstream = parts.next().unwrap_or("");
            let name = full.strip_prefix("refs/heads/").unwrap_or(full).to_string();
            let is_current = current.as_deref() == Some(name.as_str());
            let mut item = json!({
                "name": name,
                "current": is_current,
                "isDefault": default_branch.as_deref() == Some(name.as_str()),
                "worktreePath": if is_current { toplevel.clone() } else { worktrees.get(&name).cloned() },
            });
            if !upstream.is_empty() {
                item["upstreamRef"] = json!(upstream);
            }
            local.push(item);
        }
    }
    if let Some(branch) = &current {
        if !local
            .iter()
            .any(|r| r.get("name").and_then(Value::as_str) == Some(branch.as_str()))
            && git(
                cwd,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .is_some()
        {
            local.insert(
                0,
                json!({
                    "name": branch,
                    "current": true,
                    "isDefault": default_branch.as_deref() == Some(branch.as_str()),
                    "worktreePath": toplevel,
                }),
            );
        }
    }

    let local_names: std::collections::HashSet<String> = local
        .iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut remote_refs = Vec::new();
    if let Some(out) = git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(symref)",
            "refs/remotes",
        ],
    ) {
        for line in out.lines() {
            let mut parts = line.split('\t');
            let full = parts.next().unwrap_or("");
            let symref = parts.next().unwrap_or("");
            if !symref.is_empty() || full.ends_with("/HEAD") {
                continue;
            }
            let rest = full.strip_prefix("refs/remotes/").unwrap_or(full);
            let (remote_name, name) = rest.split_once('/').unwrap_or(("", rest));
            if name.is_empty() {
                continue;
            }
            if !include_matching_remote && ref_kind != "remote" && local_names.contains(name) {
                continue;
            }
            remote_refs.push(json!({
                "name": name,
                "isRemote": true,
                "remoteName": remote_name,
                "current": false,
                "isDefault": default_branch.as_deref() == Some(name) && remote_name == "origin",
                "worktreePath": null,
            }));
        }
    }

    let mut combined = match ref_kind {
        "local" => local,
        "remote" => remote_refs,
        _ => {
            let mut all = local;
            all.extend(remote_refs);
            all
        }
    };
    combined.sort_by(|a, b| {
        let pri = |v: &Value| {
            if v.get("current").and_then(Value::as_bool) == Some(true) {
                0
            } else if v.get("isDefault").and_then(Value::as_bool) == Some(true) {
                1
            } else {
                2
            }
        };
        pri(a).cmp(&pri(b)).then_with(|| {
            a.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
        })
    });
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        combined
            .retain(|r| ref_search_matches(r.get("name").and_then(Value::as_str).unwrap_or(""), q));
    }
    let total = combined.len();
    let page: Vec<Value> = combined.into_iter().skip(cursor).take(limit).collect();
    let next = if cursor + page.len() < total {
        Some(cursor + page.len())
    } else {
        None
    };
    let mut result = json!({
        "refs": page,
        "isRepo": true,
        "hasPrimaryRemote": has_primary_remote,
        "nextCursor": next,
        "totalCount": total,
    });
    if prefix.is_empty() {
        result["isAtRepositoryRoot"] = json!(true);
    } else {
        result["isAtRepositoryRoot"] = json!(false);
    }
    Ok(result)
}

pub fn worktree_paths(cwd: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Some(out) = git(cwd, &["worktree", "list", "--porcelain"]) else {
        return map;
    };
    let mut path = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            if let Some(p) = path.clone() {
                map.insert(branch.to_string(), p);
            }
        } else if line.is_empty() {
            path = None;
        }
    }
    map
}

pub fn create_ref(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let ref_name = payload
        .get("refName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if cwd.is_empty() || ref_name.is_empty() {
        return Err("cwd and refName are required".into());
    }
    if !is_repo(cwd) {
        return Err(git_command_error(
            "vcs.createRef",
            "git branch",
            cwd,
            "not a git repository",
        ));
    }
    let out = run_git(cwd, &["branch", "--", ref_name]);
    if !out.ok {
        return Err(git_command_error(
            "vcs.createRef",
            "git branch",
            cwd,
            &out.stderr,
        ));
    }
    if payload.get("switchRef").and_then(Value::as_bool) == Some(true) {
        switch_ref(&json!({ "cwd": cwd, "refName": ref_name }))?;
    }
    Ok(json!({ "refName": ref_name }))
}

pub fn switch_ref(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let ref_name = payload
        .get("refName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if cwd.is_empty() || ref_name.is_empty() {
        return Err("cwd and refName are required".into());
    }
    if !is_repo(cwd) {
        return Err(git_command_error(
            "vcs.switchRef",
            "git checkout",
            cwd,
            "not a git repository",
        ));
    }
    let local = run_git(
        cwd,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{ref_name}"),
        ],
    )
    .ok;
    let remote_full = if ref_name.contains('/') {
        format!("refs/remotes/{ref_name}")
    } else {
        format!("refs/remotes/origin/{ref_name}")
    };
    let remote = run_git(cwd, &["show-ref", "--verify", "--quiet", &remote_full]).ok;
    let out = if local {
        run_git(cwd, &["checkout", ref_name, "--"])
    } else if remote {
        let local_name = ref_name.rsplit('/').next().unwrap_or(ref_name);
        if run_git(
            cwd,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{local_name}"),
            ],
        )
        .ok
        {
            run_git(cwd, &["checkout", local_name, "--"])
        } else {
            run_git(
                cwd,
                &["checkout", "--track", "-b", local_name, &remote_full],
            )
        }
    } else {
        run_git(cwd, &["checkout", ref_name, "--"])
    };
    if !out.ok {
        return Err(git_command_error(
            "vcs.switchRef",
            "git checkout",
            cwd,
            &out.stderr,
        ));
    }
    Ok(json!({ "refName": current_branch(cwd) }))
}

pub fn init_repo(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("git");
    if cwd.is_empty() {
        return Err("cwd is required".into());
    }
    if kind != "git" {
        return Err(format!("VCS kind {kind} is not supported"));
    }
    std::fs::create_dir_all(cwd).map_err(|e| format!("cannot create {cwd}: {e}"))?;
    let out = run_git(cwd, &["init"]);
    if !out.ok {
        return Err(git_command_error("vcs.init", "git init", cwd, &out.stderr));
    }
    Ok(Value::Null)
}

pub fn git_dir(cwd: &str) -> Option<std::path::PathBuf> {
    let path = git(cwd, &["rev-parse", "--path-format=absolute", "--git-dir"])
        .or_else(|| git(cwd, &["rev-parse", "--git-dir"]))?;
    let p = std::path::PathBuf::from(&path);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(std::path::Path::new(cwd).join(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs3-vcs-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        assert!(run_git(dir.to_str().unwrap(), &["init"]).ok);
        assert!(
            run_git(
                dir.to_str().unwrap(),
                &["config", "user.email", "test@example.com"]
            )
            .ok
        );
        assert!(run_git(dir.to_str().unwrap(), &["config", "user.name", "Test"]).ok);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        assert!(run_git(dir.to_str().unwrap(), &["add", "README.md"]).ok);
        assert!(run_git(dir.to_str().unwrap(), &["commit", "-m", "init"]).ok);
        dir
    }

    #[test]
    fn list_refs_create_switch_and_init() {
        let dir = temp_repo();
        let cwd = dir.to_str().unwrap();
        let listed = list_refs(&json!({ "cwd": cwd })).unwrap();
        assert_eq!(listed["isRepo"], true);
        assert!(listed["refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["current"] == true));

        create_ref(&json!({ "cwd": cwd, "refName": "feature" })).unwrap();
        switch_ref(&json!({ "cwd": cwd, "refName": "feature" })).unwrap();
        assert_eq!(current_branch(cwd).as_deref(), Some("feature"));

        let empty = std::env::temp_dir().join(format!("rs3-init-{}", uuid::Uuid::new_v4()));
        init_repo(&json!({ "cwd": empty.to_str().unwrap() })).unwrap();
        assert!(is_repo(empty.to_str().unwrap()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn pull_without_upstream_fails() {
        let dir = temp_repo();
        let err = pull(dir.to_str().unwrap()).unwrap_err();
        assert!(err.contains("no upstream"));
        let _ = fs::remove_dir_all(&dir);
    }
}
