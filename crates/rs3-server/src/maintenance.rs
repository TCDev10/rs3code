//! Storage cleanup, database storage accounting, and related maintenance.

use crate::auth::{iso, now_ms};
use crate::db::Database;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::broadcast;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

pub struct Maintenance {
    pub t3_home: PathBuf,
    latest_report: Mutex<Option<Value>>,
    pub reports: broadcast::Sender<Value>,
    latest_db: Mutex<Option<Value>>,
    pub db_status: broadcast::Sender<Value>,
}

impl Maintenance {
    pub fn new(t3_home: PathBuf) -> Self {
        Self {
            t3_home,
            latest_report: Mutex::new(None),
            reports: broadcast::channel(16).0,
            latest_db: Mutex::new(None),
            db_status: broadcast::channel(16).0,
        }
    }

    pub fn latest_report(&self) -> Value {
        self.latest_report
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Value::Null)
    }

    pub fn latest_db(&self) -> Value {
        self.latest_db
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Value::Null)
    }

    pub fn run_cleanup(&self, db: &Database, settings: &Value) -> Value {
        let report = run_storage_cleanup(&self.t3_home, db, settings);
        *self.latest_report.lock().unwrap() = Some(report.clone());
        let _ = self.reports.send(report.clone());
        report
    }

    pub fn database_status(&self, db: &Database, mode: &str) -> Value {
        let status = database_storage_status(&self.t3_home, db, mode);
        *self.latest_db.lock().unwrap() = Some(status.clone());
        let _ = self.db_status.send(status.clone());
        status
    }

    pub fn request_reclaim(&self, db: &Database, mode: &str) -> Result<(), String> {
        let status = database_storage_status(&self.t3_home, db, mode);
        let compact = status["compactCommand"].as_str().unwrap_or("t3 doctor");
        if mode != "desktop" {
            return Err(format!("Stop T3 Code on this machine, then run: {compact}"));
        }
        if db.auto_vacuum()? != 0 {
            return Err("This database already shrinks on its own. Nothing to reclaim.".into());
        }
        let (database_bytes, reclaimable, _) = db.storage_pages().unwrap_or((0, 0, false));
        if let Some((needed, free)) =
            reclaim_space_shortfall(&self.t3_home, database_bytes.saturating_sub(reclaimable))
        {
            return Err(format!(
                "Reclaiming needs {} of free disk space on this machine. {} is free.",
                format_gib(needed),
                format_gib(free)
            ));
        }
        let path = self.t3_home.join("userdata").join("reclaim-requested");
        std::fs::write(&path, now_ms().to_string()).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(self.t3_home.join("userdata").join("reclaim-failed"));
        Ok(())
    }
}

fn database_storage_status(t3_home: &Path, db: &Database, mode: &str) -> Value {
    let (database_bytes, reclaimable, incremental) = db.storage_pages().unwrap_or((0, 0, false));
    let compact = compact_command(t3_home);
    let mut status = json!({
        "databaseBytes": database_bytes,
        "reclaimableBytes": reclaimable,
        "incrementalVacuumEnabled": incremental,
        "compactCommand": compact,
        "canReclaim": mode == "desktop",
    });
    if let Ok(reason) = std::fs::read_to_string(t3_home.join("userdata").join("reclaim-failed")) {
        let trimmed = reason.trim();
        if !trimmed.is_empty() {
            status["reclaimFailure"] = json!(trimmed);
        }
    }
    status
}

fn format_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / 1024f64.powi(3))
}

fn reclaim_space_shortfall(t3_home: &Path, live_bytes: u64) -> Option<(u64, u64)> {
    let db_dir = t3_home.join("userdata");
    let free = free_bytes(&db_dir)?;
    let copy = ((live_bytes as f64) * 1.1).ceil() as u64;
    let needed = copy.saturating_mul(2);
    if free < needed {
        Some((needed, free))
    } else {
        None
    }
}

fn free_bytes(path: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut best: Option<(usize, u64)> = None;
    for disk in &disks {
        let mount = disk.mount_point();
        if resolved.starts_with(mount) {
            let len = mount.as_os_str().len();
            if best.map(|(best_len, _)| len > best_len).unwrap_or(true) {
                best = Some((len, disk.available_space()));
            }
        }
    }
    best.map(|(_, free)| free)
}

fn compact_command(t3_home: &Path) -> String {
    let base = t3_home.to_string_lossy();
    if cfg!(windows) {
        format!("t3 doctor --base-dir \"{base}\"")
    } else {
        format!("t3 doctor --base-dir {base}")
    }
}

fn run_storage_cleanup(t3_home: &Path, db: &Database, settings: &Value) -> Value {
    let started = iso(now_ms());
    let cleanup = settings.get("storageCleanup").cloned().unwrap_or(json!({}));
    let mut entries = Vec::new();
    clean_checkpoint_refs(db);
    clean_worktrees(t3_home, db, settings, &cleanup, &mut entries);
    clean_retention(
        &t3_home.join("userdata").join("browser-artifacts"),
        cleanup
            .get("browserArtifactsAfterDays")
            .and_then(Value::as_i64),
        false,
        "browser-artifacts",
        "browser artifacts",
        "browser artifact",
        &mut entries,
    );
    clean_retention(
        &t3_home.join("userdata").join("logs"),
        cleanup.get("logsAfterDays").and_then(Value::as_i64),
        true,
        "logs",
        "rotated logs",
        "rotated log",
        &mut entries,
    );
    let mut counts = json!({ "removed": 0, "kept": 0, "failed": 0 });
    let mut bytes_freed = 0u64;
    for entry in &entries {
        let outcome = entry["outcome"].as_str().unwrap_or("kept");
        if let Some(n) = counts.get_mut(outcome) {
            *n = json!(n.as_u64().unwrap_or(0) + 1);
        }
        if outcome != "kept" {
            bytes_freed += entry["bytes"].as_u64().unwrap_or(0);
        }
    }
    json!({
        "trigger": "manual",
        "startedAt": started,
        "finishedAt": iso(now_ms()),
        "entries": entries,
        "counts": counts,
        "omittedCount": 0,
        "bytesFreed": bytes_freed,
    })
}

fn clean_checkpoint_refs(db: &Database) {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::collections::{HashMap, HashSet};

    let rows = db.deleted_checkpoint_targets();
    let mut targets: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for (thread_id, worktree, workspace, scope_id, cwd) in rows {
        let mut prefixes = vec![format!(
            "refs/t3/checkpoints/{}/turn/",
            URL_SAFE_NO_PAD.encode(thread_id.as_bytes())
        )];
        if let Some(scope_id) = scope_id {
            let digest = Sha256::digest(scope_id.as_bytes());
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            let scope_key = &hex[..32.min(hex.len())];
            prefixes.push(format!(
                "refs/t3/orchestration-v2/checkpoints/{}/ordinal/",
                URL_SAFE_NO_PAD.encode(scope_key.as_bytes())
            ));
        }
        for path in [cwd, worktree, workspace].into_iter().flatten() {
            if path.starts_with("\\\\") {
                continue;
            }
            targets
                .entry(PathBuf::from(path))
                .or_default()
                .extend(prefixes.iter().cloned());
        }
    }
    let mut repositories: HashMap<PathBuf, (PathBuf, HashSet<String>)> = HashMap::new();
    for (cwd, prefixes) in targets {
        if !cwd.exists() {
            continue;
        }
        let Some(common) = git_stdout(
            &cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) else {
            continue;
        };
        let common_dir =
            std::fs::canonicalize(common.trim()).unwrap_or_else(|_| PathBuf::from(common.trim()));
        let entry = repositories
            .entry(common_dir)
            .or_insert_with(|| (cwd.clone(), HashSet::new()));
        entry.1.extend(prefixes);
    }
    for (_common, (cwd, prefixes)) in repositories {
        let patterns: Vec<String> = if prefixes.len() <= 64 {
            prefixes
                .iter()
                .map(|p| p.trim_end_matches('/').to_string())
                .collect()
        } else {
            vec![
                "refs/t3/checkpoints/".into(),
                "refs/t3/orchestration-v2/checkpoints/".into(),
            ]
        };
        let mut args = vec![
            "for-each-ref".to_string(),
            "--format=%(refname)".to_string(),
        ];
        args.extend(patterns);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let Some(listed) = git_stdout(&cwd, &arg_refs) else {
            continue;
        };
        let refs: Vec<String> = listed
            .lines()
            .filter(|reference| {
                let ordinal_start = reference.rfind('/').map(|i| i + 1).unwrap_or(0);
                prefixes.contains(&reference[..ordinal_start])
                    && is_ordinal(&reference[ordinal_start..])
            })
            .map(str::to_owned)
            .collect();
        if refs.is_empty() {
            continue;
        }
        let stdin = refs
            .iter()
            .map(|reference| format!("delete {reference}\0\0"))
            .collect::<String>();
        let _ = git_stdin(&cwd, &["update-ref", "--no-deref", "-z", "--stdin"], &stdin);
    }
}

fn is_ordinal(value: &str) -> bool {
    value == "0"
        || (!value.is_empty()
            && !value.starts_with('0')
            && value.chars().all(|c| c.is_ascii_digit()))
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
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
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_stdin(cwd: &Path, args: &[&str], stdin: &str) -> Option<()> {
    use std::io::Write;
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    child.stdin.as_mut()?.write_all(stdin.as_bytes()).ok()?;
    child.wait().ok()?.success().then_some(())
}

fn clean_worktrees(
    t3_home: &Path,
    db: &Database,
    settings: &Value,
    cleanup: &Value,
    entries: &mut Vec<Value>,
) {
    let after_days = cleanup.get("worktreeAfterDays").and_then(Value::as_i64);
    let settled_days = cleanup
        .get("worktreeSettledAfterDays")
        .and_then(Value::as_i64);
    let on_delete = cleanup.get("worktreeOnDelete").and_then(Value::as_bool) == Some(true);
    if after_days.is_none() && settled_days.is_none() && !on_delete {
        return;
    }
    let root = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| t3_home.join("worktrees"));
    if !root.is_dir() {
        return;
    }
    let keep_when = cleanup
        .get("worktreeKeepWhen")
        .and_then(Value::as_str)
        .unwrap_or("uncommitted-changes");
    let live_paths: Vec<String> = db
        .threads(false)
        .into_iter()
        .chain(db.threads(true))
        .filter_map(|t| {
            t.get("worktreePath")
                .or_else(|| t.get("cwd"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let Ok(read) = std::fs::read_dir(&root) else {
        return;
    };
    for dirent in read.flatten() {
        let path = dirent.path();
        if !path.is_dir() {
            continue;
        }
        let path_str = path.to_string_lossy().into_owned();
        let in_use = live_paths
            .iter()
            .any(|p| path_str.starts_with(p) || p.starts_with(&path_str));
        if in_use {
            entries.push(cleanup_entry(
                "worktree",
                "kept",
                "Worktree is still attached to a thread",
                Some(&path_str),
            ));
            continue;
        }
        if keep_when == "uncommitted-changes" && has_uncommitted(&path) {
            entries.push(cleanup_entry(
                "worktree",
                "kept",
                "Worktree has uncommitted changes",
                Some(&path_str),
            ));
            continue;
        }
        let age_ok = after_days
            .map(|days| older_than(&path, days))
            .unwrap_or(on_delete);
        if !age_ok {
            entries.push(cleanup_entry(
                "worktree",
                "kept",
                "Worktree is still within retention",
                Some(&path_str),
            ));
            continue;
        }
        let bytes = dir_size(&path);
        match std::fs::remove_dir_all(&path) {
            Ok(()) => entries.push(json!({
                "kind": "worktree",
                "outcome": "removed",
                "reason": "Removed unused worktree",
                "path": path_str,
                "projectPath": null,
                "threadId": null,
                "threadTitle": null,
                "bytes": bytes,
                "files": null,
            })),
            Err(err) => entries.push(json!({
                "kind": "worktree",
                "outcome": "failed",
                "reason": err.to_string(),
                "path": path_str,
                "projectPath": null,
                "threadId": null,
                "threadTitle": null,
                "bytes": null,
                "files": null,
            })),
        }
    }
}

fn clean_retention(
    root: &Path,
    days: Option<i64>,
    rotated_logs: bool,
    kind: &str,
    label: &str,
    singular: &str,
    entries: &mut Vec<Value>,
) {
    let Some(days) = days else { return };
    if !root.exists() {
        entries.push(cleanup_entry(kind, "kept", "No expired files", None));
        return;
    }
    let mut files = 0u64;
    let mut bytes = 0u64;
    if let Err(err) = visit_expired(root, days, rotated_logs, &mut files, &mut bytes) {
        entries.push(json!({
            "kind": kind,
            "outcome": "failed",
            "reason": err,
            "path": null,
            "projectPath": null,
            "threadId": null,
            "threadTitle": null,
            "bytes": if files > 0 { json!(bytes) } else { Value::Null },
            "files": if files > 0 { json!(files) } else { Value::Null },
        }));
        return;
    }
    entries.push(json!({
        "kind": kind,
        "outcome": if files > 0 { "removed" } else { "kept" },
        "reason": if files == 0 {
            "No expired files".to_string()
        } else if files == 1 {
            format!("Removed 1 {singular}")
        } else {
            format!("Removed {files} {label}")
        },
        "path": null,
        "projectPath": null,
        "threadId": null,
        "threadTitle": null,
        "bytes": if files > 0 { json!(bytes) } else { Value::Null },
        "files": if files > 0 { json!(files) } else { Value::Null },
    }));
}

fn visit_expired(
    dir: &Path,
    days: i64,
    rotated_logs: bool,
    files: &mut u64,
    bytes: &mut u64,
) -> Result<(), String> {
    let cutoff = now_ms() - days * DAY_MS;
    let read = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for dirent in read.flatten() {
        let path = dirent.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() && rotated_logs {
            visit_expired(&path, days, true, files, bytes)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let name = dirent.file_name().to_string_lossy().into_owned();
        if rotated_logs && !is_rotated_log(&name) {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(now_ms());
        if modified < cutoff {
            let size = meta.len();
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            *files += 1;
            *bytes += size;
        }
    }
    Ok(())
}

fn is_rotated_log(name: &str) -> bool {
    let Some((stem, suffix)) = name.rsplit_once('.') else {
        return false;
    };
    suffix.chars().all(|c| c.is_ascii_digit())
        && (stem.ends_with(".log")
            || stem.ends_with(".ndjson")
            || stem.contains(".log")
            || stem.contains(".ndjson"))
}

fn older_than(path: &Path, days: i64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(now_ms());
    modified < now_ms() - days * DAY_MS
}

fn has_uncommitted(path: &Path) -> bool {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["status", "--porcelain"]).current_dir(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => !out.stdout.is_empty(),
        _ => true,
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(read) = std::fs::read_dir(path) {
        for dirent in read.flatten() {
            let p = dirent.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(meta) = std::fs::metadata(&p) {
                total += meta.len();
            }
        }
    }
    total
}

fn cleanup_entry(kind: &str, outcome: &str, reason: &str, path: Option<&str>) -> Value {
    json!({
        "kind": kind,
        "outcome": outcome,
        "reason": reason,
        "path": path,
        "projectPath": null,
        "threadId": null,
        "threadTitle": null,
        "bytes": null,
        "files": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn cleanup_removes_expired_rotated_logs() {
        let dir = std::env::temp_dir().join(format!("rs3-clean-{}", uuid::Uuid::new_v4()));
        let logs = dir.join("userdata").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let old = logs.join("server.log.1");
        std::fs::write(&old, b"old-log").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 3600);
        filetime_set(&old, old_time);
        let db = Database::open(&dir).unwrap();
        let settings = json!({ "storageCleanup": { "logsAfterDays": 1 } });
        let report = run_storage_cleanup(&dir, &db, &settings);
        assert_eq!(report["trigger"], "manual");
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn filetime_set(path: &Path, time: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }
}
