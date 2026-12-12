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
    Some(String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string())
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
    let ref_name = branch.clone().or_else(|| git(cwd, &["rev-parse", "--short", "HEAD"]));
    let remotes = git(cwd, &["remote"]).unwrap_or_default();
    let has_primary_remote = remotes.lines().any(|l| !l.trim().is_empty());
    let default_branch = git(cwd, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .map(|s| s.trim_start_matches("origin/").to_string());
    let is_default = match (&branch, &default_branch) {
        (Some(b), Some(d)) => b == d,
        (Some(b), None) => b == "main" || b == "master",
        _ => false,
    };

    let mut files: Vec<Value> = Vec::new();
    let mut insertions = 0i64;
    let mut deletions = 0i64;
    let mut numstat: std::collections::HashMap<String, (i64, i64)> = std::collections::HashMap::new();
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

    let upstream = git(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]);
    let (mut ahead, mut behind) = (0i64, 0i64);
    if upstream.is_some() {
        if let Some(counts) = git(cwd, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]) {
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
    if !std::path::Path::new(cwd).is_dir() || git(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return json!({ "refName": null, "isRepo": false });
    }
    let name = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    json!({ "refName": name, "isRepo": true })
}
