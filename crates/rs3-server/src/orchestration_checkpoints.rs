use crate::orchestration::{list, required};
use crate::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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

fn patch(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
    cap: usize,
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
        .args(["--end-of-options", from, to, "--", "."])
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
        let mut result = String::from_utf8_lossy(&bytes).into_owned();
        result.push_str(TRUNCATED);
        return Ok(result);
    }
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("Checkpoint references could not be compared".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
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
        let diff = patch(cwd, &start, required(end, "ref")?, ignore, remaining)?;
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
        if let Ok(diff) = patch(
            repo,
            required(first, "ref")?,
            required(last, "ref")?,
            ignore,
            remaining,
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

fn indexed_tree(cwd: &Path, working_dir: &Path) -> Result<(ScratchIndex, String), String> {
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
    add.args(["add", "-A", "--", "."]);
    git_text(add)?;
    let mut write = index.git(cwd);
    write.arg("write-tree");
    let tree = git_text(write)?;
    Ok((index, tree))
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
    let scope = format!("checkpoint-scope:rs3:{thread}");
    let cwd = crate::threads::thread_cwd(state, &projection["thread"]);
    let cwd = Path::new(&cwd);
    let time = crate::threads::now();
    if before
        && list(&projection, "checkpoints")
            .iter()
            .any(|entry| entry["scopeId"] == scope && entry["ordinalWithinScope"] == 0)
    {
        return Ok(());
    }
    let point = if before { 0 } else { ordinal };
    let id = format!("checkpoint:rs3:{thread}:{point}");
    let git_ref = reference(&scope, point);
    let status = if cwd.is_dir()
        && git(cwd)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .is_ok_and(|output| output.status.success())
    {
        let (_, tree) = indexed_tree(cwd, &state.t3_home.join("checkpoint-indexes"))?;
        let mut commit = git(cwd);
        commit
            .env("GIT_AUTHOR_NAME", "T3 Code")
            .env("GIT_AUTHOR_EMAIL", "checkpoint@localhost")
            .env("GIT_COMMITTER_NAME", "T3 Code")
            .env("GIT_COMMITTER_EMAIL", "checkpoint@localhost")
            .args(["commit-tree", &tree, "-m", "T3 Code checkpoint"]);
        let commit = git_text(commit)?;
        let mut update = git(cwd);
        update.args(["update-ref", &git_ref, &commit]);
        git_text(update)?;
        "ready"
    } else {
        "missing"
    };
    let prior = list(&projection, "checkpoints")
        .iter()
        .filter(|entry| {
            entry["scopeId"] == scope
                && entry["ordinalWithinScope"]
                    .as_u64()
                    .is_some_and(|ordinal| ordinal < point)
        })
        .max_by_key(|entry| entry["ordinalWithinScope"].as_u64());
    let mut files = Vec::new();
    if status == "ready" {
        if let Some(old) = prior.filter(|entry| entry["status"] == "ready") {
            let mut numstat = git(cwd);
            numstat.args([
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--end-of-options",
                required(old, "ref")?,
                &git_ref,
                "--",
                ".",
            ]);
            if let Ok(output) = numstat.output() {
                if output.status.success() {
                    for row in String::from_utf8_lossy(&output.stdout).split_terminator('\0') {
                        let fields: Vec<_> = row.splitn(3, '\t').collect();
                        if let [additions, deletions, path] = fields.as_slice() {
                            files.push(json!({"path":path,"kind":"modified",
                                "additions":additions.parse::<u64>().unwrap_or(0),
                                "deletions":deletions.parse::<u64>().unwrap_or(0)}));
                        }
                    }
                }
            }
        }
    }
    let scope_record = json!({
        "id":scope, "threadId":thread, "runId":run["id"], "nodeId":node,
        "parentScopeId":null, "providerThreadId":null, "kind":"root_run",
        "ordinalWithinParent":0, "advancesAppRunCount":true, "cwd":cwd, "createdAt":time,
    });
    let parent = prior.and_then(|entry| entry["id"].as_str());
    let record = json!({
        "id":id, "scopeId":scope, "threadId":thread,
        "runId":(!before).then_some(&run["id"]), "nodeId":node,
        "parentCheckpointId":parent, "ordinalWithinScope":point,
        "appRunOrdinal":(!before).then_some(ordinal), "ref":git_ref,
        "status":status, "files":files, "capturedAt":time,
    });
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT OR IGNORE INTO orchestration_v2_projection_checkpoint_scopes
          (scope_id,thread_id,run_id,node_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
         VALUES (?1,?2,?3,?4,'root_run',0,1,?5,?6)",
        params![scope,thread,run["id"].as_str(),node,time,scope_record.to_string()],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_checkpoints
          (checkpoint_id,thread_id,scope_id,run_id,node_id,parent_checkpoint_id,ordinal_within_scope,app_run_ordinal,status,captured_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(checkpoint_id) DO UPDATE SET status=excluded.status, captured_at=excluded.captured_at, payload_json=excluded.payload_json",
        params![id,thread,scope,(!before).then(|| run["id"].as_str()).flatten(),node,parent,point,
            (!before).then_some(ordinal),status,time,record.to_string()],
    ).map_err(|error| error.to_string())?;
    if before {
        crate::db::Database::append_thread_event(
            &tx,
            thread,
            "checkpoint-scope.created",
            "",
            &time,
            &scope_record,
        )
        .map_err(|error| error.to_string())?;
    }
    crate::db::Database::append_thread_event(
        &tx,
        thread,
        "checkpoint.captured",
        "",
        &time,
        &record,
    )
    .map_err(|error| error.to_string())?;
    if !before {
        tx.execute(
            "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.checkpointId',?2) WHERE run_id=?1",
            params![run["id"].as_str(),id],
        ).map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())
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
    let time = crate::threads::now();
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if let Some(seq) = lookup_receipt(&tx, command, "checkpoint.rollback", thread)? {
        return Ok(seq);
    }
    if cmd["restoreFiles"] != false && checkpoint["status"] == "ready" {
        let checkpoints = list(&projection, "checkpoints");
        if list(&projection, "checkpointScopes")
            .iter()
            .any(|entry| entry["repositoryPath"].is_string())
        {
            return Err(
                "Restoring multiple tracked repositories requires their checkpoint service".into(),
            );
        }
        let latest = checkpoints
            .iter()
            .filter(|entry| entry["scopeId"] == scope_id && entry["status"] == "ready")
            .max_by_key(|entry| entry["ordinalWithinScope"].as_u64())
            .ok_or("Latest checkpoint is unavailable")?;
        let cwd = Path::new(required(scope, "cwd")?);
        let (index, current) = indexed_tree(cwd, &state.t3_home.join("checkpoint-indexes"))?;
        let latest_ref = required(latest, "ref")?;
        let mut compare = git(cwd);
        compare
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{latest_ref}^{{tree}}"));
        let latest_tree = git_text(compare)?;
        if latest_tree != current {
            return Err("Workspace changed since the latest checkpoint".into());
        }
        let target = required(checkpoint, "ref")?;
        if !target.starts_with("refs/t3/") {
            return Err("Invalid checkpoint reference".into());
        }
        let mut restore = index.git(cwd);
        restore.args([
            "restore",
            "--worktree",
            &format!("--source={target}"),
            "--",
            ".",
        ]);
        git_text(restore)?;
    } else if cmd["restoreFiles"] != false
        && !matches!(checkpoint["status"].as_str(), Some("missing"))
    {
        return Err("Checkpoint files are unavailable".into());
    }

    tx.execute(
        "UPDATE orchestration_v2_projection_runs SET status='rolled_back',
            payload_json=json_set(payload_json,'$.status','rolled_back') WHERE thread_id=?1 AND ordinal>?2",
        params![thread,ordinal],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=NULL, updated_at=?2,
           payload_json=json_set(payload_json,'$.activeProviderThreadId',NULL,'$.updatedAt',?2) WHERE thread_id=?1",
        params![thread,time],
    ).map_err(|error| error.to_string())?;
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
    tx.commit().map_err(|error| error.to_string())?;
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
        std::fs::remove_dir_all(cwd).unwrap();
    }
}
