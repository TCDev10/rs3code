use crate::orchestration::{list, required};
use crate::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

const PATCH_LIMIT: usize = 10_000_000;
const TRUNCATED: &str = "\n\n[truncated]";

pub(crate) fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    command
}

fn reference(scope: &str, ordinal: u64) -> String {
    let digest = format!("{:x}", Sha256::digest(scope.as_bytes()));
    let key = URL_SAFE_NO_PAD.encode(&digest[..32]);
    format!("refs/t3/orchestration-v2/checkpoints/{key}/ordinal/{ordinal}")
}

fn patch_paths(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
    cap: usize,
    paths: &[String],
) -> Result<String, String> {
    let mut git = git(cwd);
    git.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
    ]);
    if ignore_whitespace {
        git.arg("--ignore-all-space");
    }
    let mut child = git
        .args(["--end-of-options", from, to, "--"])
        .args(paths)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > cap {
        let _ = child.kill();
        let _ = child.wait();
        bytes.truncate(cap.saturating_sub(TRUNCATED.len()));
        if let Err(error) = std::str::from_utf8(&bytes) {
            if error.error_len().is_none() {
                bytes.truncate(error.valid_up_to());
            }
        }
        let mut result = collapse_binary(&String::from_utf8_lossy(&bytes));
        result.push_str(TRUNCATED);
        return Ok(result);
    }
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("Checkpoint references could not be compared".into());
    }
    Ok(collapse_binary(&String::from_utf8_lossy(&bytes)))
}

#[cfg(test)]
fn patch(cwd: &Path, from: &str, to: &str, ignore: bool, cap: usize) -> Result<String, String> {
    patch_paths(cwd, from, to, ignore, cap, &[".".into()])
}

fn collapse_binary(patch: &str) -> String {
    let binary = |path: &str| {
        Path::new(path.trim_matches('"').trim_end_matches('\t'))
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "pdf"
                        | "png"
                        | "jpeg"
                        | "jpg"
                        | "gif"
                        | "bmp"
                        | "webp"
                        | "ico"
                        | "tif"
                        | "tiff"
                        | "avif"
                        | "mp4"
                        | "webm"
                        | "mov"
                        | "mp3"
                        | "wav"
                        | "ogg"
                        | "woff"
                        | "woff2"
                        | "ttf"
                        | "otf"
                        | "zip"
                        | "tar"
                        | "gz"
                        | "7z"
                        | "rar"
                        | "sqlite"
                        | "sqlite3"
                        | "docx"
                        | "xlsx"
                        | "pptx"
                        | "odt"
                        | "ods"
                        | "odp"
                        | "epub"
                )
            })
    };
    let mut result = String::new();
    let mut lines = patch.split_inclusive('\n').peekable();
    let mut skipping = false;
    let mut in_header = false;
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") {
            skipping = false;
            in_header = true;
        }
        if skipping {
            continue;
        }
        if line.starts_with("@@") {
            in_header = false;
        }
        if in_header {
            if let Some(old) = line.strip_prefix("--- ") {
                if let Some(new) = lines.peek().and_then(|line| line.strip_prefix("+++ ")) {
                    let old = old.trim_end_matches(['\n', '\r', '\t']);
                    let new = new.trim_end_matches(['\n', '\r', '\t']);
                    if binary(if new == "/dev/null" { old } else { new }) {
                        result.push_str(&format!("Binary files {old} and {new} differ\n"));
                        lines.next();
                        skipping = true;
                        continue;
                    }
                }
            }
        }
        result.push_str(line);
    }
    result
}

fn git_bytes(mut command: Command) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(PATCH_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > PATCH_LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Git output exceeded the checkpoint limit".into());
    }
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("Git rejected the checkpoint operation".into());
    }
    Ok(bytes)
}

fn changed_paths(cwd: &Path, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
    let mut diff = git(cwd);
    diff.args([
        "diff",
        "--name-only",
        "--no-renames",
        "--no-ext-diff",
        "-z",
        "--end-of-options",
        from,
        to,
        "--",
    ]);
    let bytes = git_bytes(diff)?;
    let names = std::str::from_utf8(&bytes).map_err(|_| "Git returned a non-UTF-8 filename")?;
    Ok(names.split_terminator('\0').map(str::to_owned).collect())
}

fn authored_paths(cwd: &Path, from: &str, to: &str) -> Result<Option<BTreeSet<String>>, String> {
    let parents = |ref_name: &str| {
        let mut command = git(cwd);
        command.args([
            "show",
            "-s",
            "--format=%ct %P",
            "--end-of-options",
            ref_name,
        ]);
        let raw = git_text(command)?;
        Ok::<_, String>(
            raw.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    let before = parents(from)?;
    let after = parents(to)?;
    let (Some(start), Some(end)) = (before.get(1), after.get(1)) else {
        return Ok(None);
    };
    if start == end {
        return Ok(None);
    }
    let timestamp = before[0]
        .parse::<u64>()
        .map_err(|_| "Invalid checkpoint time")?;
    let mut retained = changed_paths(cwd, start, from)?;
    retained.extend(changed_paths(cwd, end, to)?);

    let mut remote = git(cwd);
    remote.args([
        "log",
        "-g",
        "--remotes",
        &format!("--max-age={timestamp}"),
        "--format=%H %gs",
    ]);
    // Without readable reflogs every recent commit stays attributed, as before.
    let remote = git_text(remote).unwrap_or_default();
    let proves_fetch = remote
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, operation)| operation.starts_with("fetch") || operation.starts_with("pull"));
    let fetched_roots: HashSet<_> = proves_fetch.map(|(commit, _)| commit).collect();
    let mut local = git(cwd);
    local.args([
        "log",
        "-g",
        "--branches",
        "HEAD",
        &format!("--max-age={timestamp}"),
        "--format=%H %gs",
    ]);
    let local = git_text(local).unwrap_or_default();
    let created: HashSet<_> = local
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, operation)| {
            operation.starts_with("commit")
                || operation.starts_with("merge")
                || operation.starts_with("cherry-pick")
        })
        .map(|(commit, _)| commit)
        .collect();
    let mut ancestry = git(cwd);
    ancestry.args([
        "rev-list",
        &format!("--max-age={timestamp}"),
        &format!("{start}..{end}"),
    ]);
    let recent = git_text(ancestry).unwrap_or_default();
    let commits: Vec<_> = recent.lines().collect();
    if commits.len() > 512 || fetched_roots.len() > 64 {
        return Ok(None);
    }
    for commit in commits {
        let imported = !created.contains(commit)
            && fetched_roots.iter().any(|tip| {
                let mut query = git(cwd);
                query
                    .args(["merge-base", "--is-ancestor", commit, tip])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                query.status().is_ok_and(|status| status.success())
            });
        if imported {
            continue;
        }
        let mut list = git(cwd);
        list.args([
            "show",
            "--format=",
            "--name-only",
            "--diff-merges=remerge",
            "--no-renames",
            "-z",
            commit,
            "--",
        ]);
        let bytes = git_bytes(list)?;
        let names = std::str::from_utf8(&bytes).map_err(|_| "Git returned a non-UTF-8 filename")?;
        retained.extend(
            names
                .split_terminator('\0')
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        );
    }
    let mut removed = git(cwd);
    removed.args([
        "log",
        "--format=",
        "--name-only",
        "--no-renames",
        "-z",
        &format!("{end}..{start}"),
        "--",
    ]);
    let bytes = git_bytes(removed)?;
    let names = std::str::from_utf8(&bytes).map_err(|_| "Git returned a non-UTF-8 filename")?;
    retained.extend(
        names
            .split_terminator('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
    );
    Ok(Some(retained))
}

fn nested_paths(cwd: &Path, scopes: &[Value]) -> Vec<String> {
    let base = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let submodules = std::fs::read_to_string(cwd.join(".gitmodules")).unwrap_or_default();
    let declared: HashSet<_> = submodules
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "path")
        .map(|(_, value)| value.trim().trim_matches('"'))
        .collect();
    let mut nested = BTreeSet::new();
    for scope in scopes {
        let Some(child) = scope["cwd"].as_str().map(Path::new) else {
            continue;
        };
        let child = child.canonicalize().unwrap_or_else(|_| child.to_owned());
        let Ok(path) = child.strip_prefix(&base) else {
            continue;
        };
        let path = path.to_string_lossy().replace('\\', "/");
        if !path.is_empty() && !declared.contains(path.as_str()) {
            nested.insert(path);
        }
    }
    nested.into_iter().collect()
}

fn pathspecs(excluded: &[String]) -> Vec<String> {
    std::iter::once(".".to_owned())
        .chain(
            excluded
                .iter()
                .map(|path| format!(":(exclude,literal){path}")),
        )
        .collect()
}

fn review_patch(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore: bool,
    cap: usize,
    scopes: &[Value],
) -> Result<String, String> {
    let paths = pathspecs(&nested_paths(cwd, scopes));
    let retained = authored_paths(cwd, from, to).ok().flatten();
    let Some(retained) = retained else {
        return patch_paths(cwd, from, to, ignore, cap, &paths);
    };
    if retained.is_empty() {
        return Ok(String::new());
    }
    let excluded: Vec<_> = paths.into_iter().skip(1).collect();
    let mut prefix = git(cwd);
    prefix.args(["rev-parse", "--show-prefix"]);
    let prefix = git_text(prefix)?;
    let mut result = String::new();
    let mut paths = Vec::new();
    let mut length = 0;
    for path in retained
        .into_iter()
        .filter(|path| path.starts_with(&prefix))
        .map(|path| format!(":(top,literal){path}"))
    {
        length += path.encode_utf16().count() + 1;
        paths.push(path);
        if length >= 12_000 {
            let mut batch = std::mem::take(&mut paths);
            batch.extend(excluded.iter().cloned());
            result.push_str(&patch_paths(
                cwd,
                from,
                to,
                ignore,
                cap.saturating_sub(result.len()),
                &batch,
            )?);
            if result.ends_with(TRUNCATED) {
                return Ok(result);
            }
            length = 0;
        }
    }
    if !paths.is_empty() {
        paths.extend(excluded);
        result.push_str(&patch_paths(
            cwd,
            from,
            to,
            ignore,
            cap.saturating_sub(result.len()),
            &paths,
        )?);
    }
    Ok(result)
}

fn relative_path(base: &Path, target: &Path) -> String {
    let mut base = base.components().peekable();
    let mut target = target.components().peekable();
    while base.peek().is_some() && base.peek() == target.peek() {
        base.next();
        target.next();
    }
    let mut relative = std::path::PathBuf::new();
    relative.extend(base.map(|_| ".."));
    relative.extend(target.map(|part| part.as_os_str()));
    relative.to_string_lossy().replace('\\', "/")
}

pub(crate) fn diff(state: &AppState, input: &Value, full: bool) -> Result<Value, String> {
    let id = required(input, "threadId")?;
    let from = if full {
        0
    } else {
        input["fromTurnCount"]
            .as_u64()
            .ok_or("Invalid fromTurnCount")?
    };
    let to = input["toTurnCount"].as_u64().ok_or("Invalid toTurnCount")?;
    if from > to {
        return Err("fromTurnCount must be less than or equal to toTurnCount".into());
    }
    let mut result = json!({"threadId":id, "fromTurnCount":from, "toTurnCount":to, "diff":""});
    if from == to {
        return Ok(result);
    }

    let projection = state.db.thread_projection(id).ok_or("Thread not found")?;
    let scopes = list(&projection, "checkpointScopes");
    let checkpoints = list(&projection, "checkpoints");
    let runs = list(&projection, "runs");
    let turns: Vec<_> = checkpoints
        .iter()
        .filter(|checkpoint| {
            matches!(checkpoint["status"].as_str(), Some("ready" | "missing"))
                && !checkpoint["runId"].is_null()
                && runs.iter().any(|run| {
                    run["id"] == checkpoint["runId"]
                        && matches!(
                            run["status"].as_str(),
                            Some("completed" | "interrupted" | "cancelled")
                        )
                })
        })
        .collect();
    let end = turns
        .iter()
        .find(|checkpoint| checkpoint["appRunOrdinal"] == to)
        .ok_or("Destination turn checkpoint is unavailable")?;
    let scope = scopes
        .iter()
        .find(|scope| scope["id"] == end["scopeId"])
        .ok_or("Checkpoint workspace is unavailable")?;
    let cwd = Path::new(required(scope, "cwd")?);
    let ignore = input["ignoreWhitespace"].as_bool().unwrap_or(true);
    let mut remaining = PATCH_LIMIT;
    if end["status"] == "ready" {
        let start = if from == 0 {
            let root = scopes
                .iter()
                .find(|scope| scope["kind"] == "root_run")
                .ok_or("Root checkpoint scope is unavailable")?;
            reference(required(root, "id")?, 0)
        } else {
            let parent = (from + 1 == to)
                .then(|| {
                    checkpoints.iter().find(|checkpoint| {
                        checkpoint["scopeId"] == end["scopeId"]
                            && checkpoint["status"] == "ready"
                            && checkpoint["ordinalWithinScope"]
                                .as_u64()
                                .and_then(|ord| ord.checked_add(1))
                                == end["ordinalWithinScope"].as_u64()
                    })
                })
                .flatten();
            let start = parent
                .or_else(|| {
                    turns.iter().copied().find(|checkpoint| {
                        checkpoint["appRunOrdinal"] == from && checkpoint["status"] == "ready"
                    })
                })
                .ok_or("Source turn checkpoint is unavailable")?;
            required(start, "ref")?.to_owned()
        };
        let diff = review_patch(
            cwd,
            &start,
            required(end, "ref")?,
            ignore,
            remaining,
            scopes,
        )?;
        remaining = remaining.saturating_sub(diff.len());
        result["diff"] = json!(diff);
    }
    let mut repos = Vec::new();
    let mut has_repos = false;
    for repository in scopes
        .iter()
        .filter(|scope| scope["repositoryPath"].is_string())
    {
        has_repos = true;
        let mut range: Vec<_> = checkpoints
            .iter()
            .filter(|checkpoint| {
                checkpoint["scopeId"] == repository["id"]
                    && checkpoint["status"] == "ready"
                    && checkpoint["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|ordinal| (from..=to).contains(&ordinal))
            })
            .collect();
        range.sort_by_key(|checkpoint| checkpoint["ordinalWithinScope"].as_u64());
        let Some(first) = range.first().copied() else {
            continue;
        };
        let Some(last) = range
            .iter()
            .rev()
            .find(|entry| !entry["runId"].is_null())
            .copied()
        else {
            continue;
        };
        if first["id"] == last["id"] || remaining == 0 {
            continue;
        }
        let repo = Path::new(required(repository, "cwd")?);
        if let Ok(diff) = review_patch(
            repo,
            required(first, "ref")?,
            required(last, "ref")?,
            ignore,
            remaining,
            scopes,
        ) {
            if diff.is_empty() {
                continue;
            }
            remaining = remaining.saturating_sub(diff.len());
            repos.push(json!({
                "name":repository["label"].as_str().or_else(|| repo.file_name().and_then(|name| name.to_str())).unwrap_or("Repository"),
                "repositoryPath": repository["repositoryPath"], "relativePath":relative_path(cwd, repo), "diff":diff,
            }));
        }
    }
    if has_repos {
        result["repositories"] = json!(repos);
    }
    Ok(result)
}

fn git_text(mut command: Command) -> Result<String, String> {
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Git rejected the checkpoint operation".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

struct ScratchIndex(std::path::PathBuf);

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl ScratchIndex {
    fn git(&self, cwd: &Path) -> Command {
        let mut command = git(cwd);
        command.env("GIT_INDEX_FILE", &self.0);
        command
    }
}

fn indexed_tree_excluding(
    cwd: &Path,
    working_dir: &Path,
    excluded: &[String],
) -> Result<(ScratchIndex, String), String> {
    std::fs::create_dir_all(working_dir).map_err(|error| error.to_string())?;
    let index = ScratchIndex(working_dir.join(format!("index-{}", uuid::Uuid::new_v4())));
    let mut read = index.git(cwd);
    read.args(["read-tree", "HEAD"]);
    if git_text(read).is_err() {
        let mut empty = index.git(cwd);
        empty.args(["read-tree", "--empty"]);
        git_text(empty)?;
    }
    let mut add = index.git(cwd);
    add.args(["add", "-A", "--"]).args(pathspecs(excluded));
    git_text(add)?;
    let mut write = index.git(cwd);
    write.arg("write-tree");
    let tree = git_text(write)?;
    Ok((index, tree))
}

#[cfg(test)]
fn indexed_tree(cwd: &Path, working_dir: &Path) -> Result<(ScratchIndex, String), String> {
    indexed_tree_excluding(cwd, working_dir, &[])
}

fn checkpoint_commit(cwd: &Path, tree: &str) -> Result<String, String> {
    let mut commit = git(cwd);
    commit
        .env("GIT_AUTHOR_NAME", "T3 Code")
        .env("GIT_AUTHOR_EMAIL", "checkpoint@localhost")
        .env("GIT_COMMITTER_NAME", "T3 Code")
        .env("GIT_COMMITTER_EMAIL", "checkpoint@localhost")
        .args(["commit-tree", tree, "-m", "T3 Code checkpoint"]);
    let mut head = git(cwd);
    head.args(["rev-parse", "--verify", "HEAD"]);
    if let Ok(head) = git_text(head) {
        commit.args(["-p", &head]);
    }
    git_text(commit)
}

fn repository_scopes(state: &AppState, thread: &Value, root: &Value, time: &str) -> Vec<Value> {
    let Some(project) = thread["projectId"]
        .as_str()
        .and_then(|id| state.db.project(id))
    else {
        return Vec::new();
    };
    let root_dir = Path::new(root["cwd"].as_str().unwrap_or_default())
        .canonicalize()
        .ok();
    let mut used = HashSet::new();
    list(&project,"trackedFolders").iter().filter_map(|folder| {
        let repository = folder["path"].as_str()?;
        let path = thread["rs3TrackedWorktrees"][repository].as_str().unwrap_or(repository);
        let cwd = Path::new(path).canonicalize().ok()?;
        if root_dir.as_ref() == Some(&cwd) || !used.insert(cwd.clone()) { return None; }
        let mut top = git(&cwd);
        top.args(["rev-parse","--show-toplevel"]);
        if Path::new(&git_text(top).ok()?).canonicalize().ok()? != cwd { return None; }
        let id = format!("{}:repository:{:x}",root["id"].as_str()?,Sha256::digest(repository.as_bytes()));
        Some(json!({
            "id":id,"threadId":thread["id"],"runId":root["runId"],"nodeId":root["nodeId"],
            "parentScopeId":root["id"],"providerThreadId":null,"kind":"manual","ordinalWithinParent":0,
            "advancesAppRunCount":false,"cwd":cwd,"repositoryPath":repository,
            "label":folder["name"].as_str().unwrap_or(repository),"createdAt":time,
        }))
    }).collect()
}

pub(crate) fn capture(
    state: &AppState,
    thread: &str,
    run: &str,
    before: bool,
) -> Result<(), String> {
    use rusqlite::params;
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let run = list(&projection, "runs")
        .iter()
        .find(|row| row["id"] == run)
        .ok_or("Run not found")?;
    let ordinal = run["ordinal"]
        .as_u64()
        .ok_or("Run ordinal is unavailable")?;

    let node = required(run, "rootNodeId")?;
    let time = crate::threads::now();
    let cwd = crate::threads::thread_cwd(state, &projection["thread"]);
    let root = json!({
        "id":format!("checkpoint-scope:rs3:{thread}"), "threadId":thread,"runId":run["id"],"nodeId":node,
        "parentScopeId":null,"providerThreadId":null,"kind":"root_run","ordinalWithinParent":0,
        "advancesAppRunCount":true,"cwd":cwd,"createdAt":time,
    });
    let _capture = state.turns.checkpoints.lock().unwrap();
    let mut scopes = vec![root];
    scopes.extend(repository_scopes(
        state,
        &projection["thread"],
        &scopes[0],
        &time,
    ));
    let checkpoints = list(&projection, "checkpoints");
    let mut captures = Vec::new();
    for scope in &scopes {
        let scope_id = required(scope, "id")?;
        let is_root = scope["kind"] == "root_run";
        let point = if before {
            ordinal.saturating_sub(1)
        } else {
            ordinal
        };
        if before
            && checkpoints
                .iter()
                .any(|entry| entry["scopeId"] == scope_id && entry["ordinalWithinScope"] == point)
        {
            continue;
        }
        let ref_name = reference(scope_id, point);
        let cwd = Path::new(required(scope, "cwd")?);
        let status = if projection["thread"]["lineage"]["sideChat"] == true {
            "missing"
        } else if cwd.is_dir()
            && git(cwd)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .is_ok_and(|output| output.status.success())
        {
            let (_, tree) = indexed_tree_excluding(
                cwd,
                &state.t3_home.join("checkpoint-indexes"),
                &nested_paths(cwd, &scopes),
            )?;
            let commit = checkpoint_commit(cwd, &tree)?;
            let mut update = git(cwd);
            update.args(["update-ref", &ref_name, &commit]);
            git_text(update)?;
            "ready"
        } else {
            "missing"
        };
        let prior = checkpoints
            .iter()
            .filter(|entry| {
                entry["scopeId"] == scope_id
                    && entry["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|ordinal| ordinal < point)
            })
            .max_by_key(|entry| entry["ordinalWithinScope"].as_u64());
        let mut files = Vec::new();
        if status == "ready" {
            if let Some(old) = prior.filter(|entry| entry["status"] == "ready") {
                let previous = required(old, "ref")?;
                let retained = authored_paths(cwd, previous, &ref_name).ok().flatten();
                let mut numstat = git(cwd);
                numstat
                    .args([
                        "diff",
                        "--numstat",
                        "-z",
                        "--no-renames",
                        "--end-of-options",
                        previous,
                        &ref_name,
                        "--",
                    ])
                    .args(pathspecs(&nested_paths(cwd, &scopes)));
                if let Ok(bytes) = git_bytes(numstat) {
                    for row in String::from_utf8_lossy(&bytes).split_terminator('\0') {
                        let fields: Vec<_> = row.splitn(3, '\t').collect();
                        if let [additions, deletions, path] = fields.as_slice() {
                            if retained
                                .as_ref()
                                .is_some_and(|paths| !paths.contains(*path))
                            {
                                continue;
                            }
                            files.push(json!({"path":path,"kind":"modified",
                                "additions":additions.parse::<u64>().unwrap_or(0),
                                "deletions":deletions.parse::<u64>().unwrap_or(0)}));
                        }
                    }
                }
            }
        }
        let id = format!("checkpoint:rs3:{scope_id}:{point}");
        let record = json!({
            "id":id,"scopeId":scope_id,"threadId":thread,"runId":(!before).then_some(&run["id"]),
            "nodeId":node,"parentCheckpointId":prior.and_then(|entry| entry["id"].as_str()),
            "ordinalWithinScope":point,"appRunOrdinal":(!before && is_root).then_some(ordinal),
            "ref":ref_name,"status":status,"files":files,"capturedAt":time,
        });
        captures.push((scope, record));
    }
    if captures.is_empty() {
        return Ok(());
    }
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    for (scope, record) in captures {
        let scope_id = scope["id"].as_str();
        let scope_created = tx.execute(
            "INSERT OR IGNORE INTO orchestration_v2_projection_checkpoint_scopes
              (scope_id,thread_id,run_id,node_id,parent_scope_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,?6,0,?7,?8,?9)",
            params![scope_id,thread,run["id"].as_str(),node,scope["parentScopeId"].as_str(),scope["kind"].as_str(),
                scope["advancesAppRunCount"].as_bool(),time,scope.to_string()],
        ).map_err(|error| error.to_string())?;
        if scope_created == 1 {
            crate::db::Database::append_thread_event(
                &tx,
                thread,
                "checkpoint-scope.created",
                "",
                &time,
                scope,
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO orchestration_v2_projection_checkpoints
              (checkpoint_id,thread_id,scope_id,run_id,node_id,parent_checkpoint_id,ordinal_within_scope,app_run_ordinal,status,captured_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(checkpoint_id) DO UPDATE SET status=excluded.status,captured_at=excluded.captured_at,payload_json=excluded.payload_json",
            params![record["id"].as_str(),thread,scope_id,record["runId"].as_str(),node,record["parentCheckpointId"].as_str(),
                record["ordinalWithinScope"].as_u64(),record["appRunOrdinal"].as_u64(),record["status"].as_str(),time,record.to_string()],
        ).map_err(|error| error.to_string())?;
        crate::db::Database::append_thread_event(
            &tx,
            thread,
            "checkpoint.captured",
            "",
            &time,
            &record,
        )
        .map_err(|e| e.to_string())?;
        if !before && scope["kind"] == "root_run" {
            tx.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.checkpointId',?2) WHERE run_id=?1",
                params![run["id"].as_str(),record["id"].as_str()],
            ).map_err(|error| error.to_string())?;
        }
    }
    tx.commit().map_err(|error| error.to_string())
}

struct Restore {
    cwd: std::path::PathBuf,
    working_dir: std::path::PathBuf,
    expected: String,
    target: String,
    excluded: Vec<String>,
}

impl Restore {
    fn apply(&self, expected: &str, source: &str) -> Result<(), String> {
        let (index, current) =
            indexed_tree_excluding(&self.cwd, &self.working_dir, &self.excluded)?;
        if current != expected {
            return Err("Workspace changed since the latest checkpoint".into());
        }
        let mut restore = index.git(&self.cwd);
        restore
            .args(["restore", "--worktree", &format!("--source={source}"), "--"])
            .args(pathspecs(&self.excluded));
        git_text(restore)?;
        Ok(())
    }

    fn forward(&self) -> Result<(), String> {
        self.apply(&self.expected, &self.target)
    }

    fn reverse(&self) -> Result<(), String> {
        self.apply(&self.target, &self.expected)
    }
}

fn checkpoint_tree(cwd: &Path, checkpoint: &Value) -> Result<String, String> {
    let reference = required(checkpoint, "ref")?;
    if !reference.starts_with("refs/t3/") {
        return Err("Invalid checkpoint reference".into());
    }
    let mut git = git(cwd);
    git.args(["rev-parse", "--verify", "--end-of-options"])
        .arg(format!("{reference}^{{tree}}"));
    git_text(git)
}

fn restoration_plan(
    state: &AppState,
    projection: &Value,
    root: &Value,
    point: &Value,
    ordinal: u64,
) -> Result<Vec<Restore>, String> {
    let scopes = list(projection, "checkpointScopes");
    let checkpoints = list(projection, "checkpoints");
    let working_dir = state.t3_home.join("checkpoint-indexes");
    let mut plan = Vec::new();
    for scope in scopes {
        let root_scope = scope["id"] == root["id"];
        if !root_scope && !scope["repositoryPath"].is_string() {
            continue;
        }
        let entries = || {
            checkpoints
                .iter()
                .filter(|entry| entry["scopeId"] == scope["id"] && entry["status"] == "ready")
        };
        let target = if root_scope {
            (point["status"] == "ready").then_some(point)
        } else {
            entries()
                .filter(|entry| {
                    entry["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|count| count >= ordinal)
                })
                .min_by_key(|entry| entry["ordinalWithinScope"].as_u64())
        };
        let Some(target) = target else {
            continue;
        };
        let latest = entries()
            .max_by_key(|entry| entry["ordinalWithinScope"].as_u64())
            .ok_or("Latest checkpoint is unavailable")?;
        if target["id"] == latest["id"] {
            continue;
        }
        let cwd = Path::new(required(scope, "cwd")?);
        let expected = checkpoint_tree(cwd, latest)?;
        let target = checkpoint_tree(cwd, target)?;
        let excluded = nested_paths(cwd, scopes);
        let (_, current) = indexed_tree_excluding(cwd, &working_dir, &excluded)?;
        if current != expected {
            return Err("Workspace changed since the latest checkpoint".into());
        }
        plan.push(Restore {
            cwd: cwd.to_owned(),
            working_dir: working_dir.clone(),
            expected,
            target,
            excluded,
        });
    }
    Ok(plan)
}

pub(crate) fn rollback(state: &AppState, cmd: &Value) -> Result<i64, String> {
    use crate::orchestration_commands::{lookup_receipt, receipt};
    use rusqlite::params;
    let thread = required(cmd, "threadId")?;
    let command = required(cmd, "commandId")?;
    let id = required(cmd, "checkpointId")?;
    let scope_id = required(cmd, "scopeId")?;
    if let Some(seq) = lookup_receipt(
        &state.db.conn.lock().unwrap(),
        command,
        "checkpoint.rollback",
        thread,
    )? {
        return Ok(seq);
    }
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let runs = list(&projection, "runs");
    if runs.iter().any(|run| {
        matches!(
            run["status"].as_str(),
            Some("preparing" | "queued" | "starting" | "running" | "waiting")
        )
    }) {
        return Err("Stop the thread and clear its queue before rolling back".into());
    }
    let checkpoint = list(&projection, "checkpoints")
        .iter()
        .find(|entry| entry["id"] == id && entry["scopeId"] == scope_id)
        .ok_or("Checkpoint not found")?;
    let scope = list(&projection, "checkpointScopes")
        .iter()
        .find(|entry| entry["id"] == scope_id)
        .ok_or("Checkpoint scope not found")?;
    if scope["kind"] != "root_run" {
        return Err("Checkpoint is outside the root turn scope".into());
    }
    let ordinal = checkpoint["appRunOrdinal"].as_u64().unwrap_or(0);

    let native = state.db.native_thread_id(thread).filter(|native| {
        crate::orchestration::provider_driver(
            state,
            projection["thread"]["providerInstanceId"]
                .as_str()
                .unwrap_or_default(),
        ) == Some("codex")
            && runs
                .iter()
                .any(|run| run["rs3NativeThreadId"] == native.as_str())
    });
    for run in runs.iter().filter(|run| {
        run["ordinal"].as_u64().is_some_and(|count| count > ordinal)
            && run["status"] != "rolled_back"
            && !run["startedAt"].is_null()
    }) {
        if run["rs3NativeThreadId"].is_null() && run["providerThreadId"].is_null() {
            continue;
        }
        if native
            .as_deref()
            .is_none_or(|id| run["rs3NativeThreadId"] != id)
            || run["rs3NativeTurnId"].is_null()
        {
            return Err(
                "The provider conversation cannot be rolled back to this checkpoint".into(),
            );
        }
    }
    let known_removed: Vec<_> = runs
        .iter()
        .filter(|run| {
            run["ordinal"].as_u64().is_some_and(|count| count > ordinal)
                && run["status"] != "rolled_back"
                && native
                    .as_deref()
                    .is_some_and(|id| run["rs3NativeThreadId"] == id)
        })
        .filter_map(|run| run["rs3NativeTurnId"].as_str().map(str::to_owned))
        .collect();
    let kept = runs
        .iter()
        .rev()
        .filter(|run| {
            run["ordinal"]
                .as_u64()
                .is_some_and(|count| count <= ordinal)
                && native
                    .as_deref()
                    .is_some_and(|id| run["rs3NativeThreadId"] == id)
        })
        .find_map(|run| run["rs3NativeTurnId"].as_str());
    let time = crate::threads::now();
    let native_cwd = native
        .as_ref()
        .map(|_| crate::threads::thread_cwd(state, &projection["thread"]));
    let _workspace = state.turns.checkpoints.lock().unwrap();
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if let Some(seq) = lookup_receipt(&tx, command, "checkpoint.rollback", thread)? {
        return Ok(seq);
    }

    let mut restored: Vec<&Restore> = Vec::new();
    let plan = if cmd["restoreFiles"] != false {
        if !matches!(checkpoint["status"].as_str(), Some("ready" | "missing")) {
            return Err("Checkpoint files are unavailable".into());
        }
        restoration_plan(state, &projection, scope, checkpoint, ordinal)?
    } else {
        Vec::new()
    };

    tx.execute(
        "UPDATE orchestration_v2_projection_runs SET status='rolled_back',
            payload_json=json_set(payload_json,'$.status','rolled_back') WHERE thread_id=?1 AND ordinal>?2",
        params![thread,ordinal],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?3,updated_at=?2,
           payload_json=json_set(payload_json,'$.activeProviderThreadId',NULL,'$.updatedAt',?2) WHERE thread_id=?1",
        params![thread,time,native.as_ref().map(|id|format!("rs3-native:{id}"))],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orchestration_v2_projection_checkpoints SET status='stale',
          payload_json=json_set(payload_json,'$.status','stale')
          WHERE thread_id=?1 AND ordinal_within_scope>?2",
        params![thread, ordinal],
    )
    .map_err(|error| error.to_string())?;
    for run in runs
        .iter()
        .filter(|run| run["ordinal"].as_u64().is_some_and(|count| count > ordinal))
    {
        let mut record = run.clone();
        record["status"] = json!("rolled_back");
        crate::db::Database::append_thread_event(
            &tx,
            thread,
            "run.updated",
            command,
            &time,
            &record,
        )
        .map_err(|error| error.to_string())?;
    }
    let mut thread_record = projection["thread"].clone();
    thread_record["activeProviderThreadId"] = Value::Null;
    thread_record["updatedAt"] = json!(time);
    let seq = crate::db::Database::append_thread_event(
        &tx,
        thread,
        "thread.metadata-updated",
        command,
        &time,
        &thread_record,
    )
    .map_err(|error| error.to_string())?;
    receipt(&tx, command, "checkpoint.rollback", thread, &time, seq)?;

    for repo in &plan {
        if let Err(error) = repo.forward() {
            for completed in restored.into_iter().rev() {
                let _ = completed.reverse();
            }
            return Err(error);
        }
        restored.push(repo);
    }

    if let Some(native) = &native {
        if !known_removed.is_empty() {
            let result = tokio::runtime::Handle::try_current()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime.block_on(crate::codex_session::rewind(
                        native_cwd.as_deref().unwrap_or_default(),
                        native,
                        kept,
                        &known_removed,
                    ))
                });
            if let Err(error) = result {
                for completed in restored.into_iter().rev() {
                    let _ = completed.reverse();
                }
                return Err(error);
            }
        }
    }
    if let Err(error) = tx.commit() {
        for completed in restored.into_iter().rev() {
            let _ = completed.reverse();
        }
        return Err(error.to_string());
    }
    Ok(seq)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_snapshots_without_replacing_the_users_index() {
        let cwd = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("checkpoint-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let mut init = git(&cwd);
        init.args(["init", "-q"]);
        git_text(init).unwrap();
        git_text({
            let mut command = git(&cwd);
            command.args(["config", "core.autocrlf", "false"]);
            command
        })
        .unwrap();
        std::fs::write(cwd.join("example.txt"), "before\n").unwrap();
        let (_, before) = indexed_tree(&cwd, &cwd.join(".git").join("rs3-indexes")).unwrap();
        std::fs::write(cwd.join("example.txt"), "after\n").unwrap();
        let (_, after) = indexed_tree(&cwd, &cwd.join(".git").join("rs3-indexes")).unwrap();
        let patch_text = patch(&cwd, &before, &after, true, 1000).unwrap();
        assert!(patch_text.contains("-before\n") && patch_text.contains("+after\n"));
        assert!(patch(&cwd, &before, &after, false, 32)
            .unwrap()
            .ends_with(TRUNCATED));
        assert!(patch(&cwd, "refs/nonexistent/t3-checkpoint", &after, true, 1000).is_err());
        let mut status = git(&cwd);
        status.args(["status", "--short"]);
        assert_eq!(git_text(status).unwrap(), "?? example.txt");
        let restore = Restore {
            cwd: cwd.clone(),
            working_dir: cwd.join(".git").join("rs3-indexes"),
            expected: after,
            target: before,
            excluded: vec![],
        };
        restore.forward().unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("example.txt")).unwrap(),
            "before\n"
        );
        assert!(restore.forward().is_err());
        restore.reverse().unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("example.txt")).unwrap(),
            "after\n"
        );
        std::fs::remove_dir_all(cwd).unwrap();
    }
}
