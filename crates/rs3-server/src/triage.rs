//! In-app triage session files and composer prompt.

use crate::auth::{iso, now_ms};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const PLAYBOOK: &str = include_str!("../assets/triage-playbook.md");
const REPO_URL: &str = "https://github.com/pingdotgg/t3code";

static CLONING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

pub fn prepare(t3_home: &Path, input: &Value) -> Result<Value, String> {
    let state_dir = t3_home.join("userdata");
    let stamp = iso(now_ms()).replace(':', "-").replace('.', "-");
    let session_dir = state_dir.join("triage").join(&stamp);
    std::fs::create_dir_all(&session_dir).map_err(|e| e.to_string())?;
    let context_path = session_dir.join("context.md");
    let prompt_path = session_dir.join("triage-playbook.md");
    let client = describe_client(input.get("client"));
    let source = start_source_clone(t3_home);
    let context = format!(
        "# T3 Code triage context\n\nGenerated at: {}\nStarted from: the T3 Code app ({client})\nOS: {} {}\nServer: running (pid {}, version {})\nState directory: {}\nDatabase: {}\nSettings: {}\nLogs: {}\nTrace: {}\nSecrets: {}\nSource cache: {}\n{}\n",
        iso(now_ms()),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        state_dir.display(),
        state_dir.join("statev2.sqlite").display(),
        state_dir.join("settings.json").display(),
        state_dir.join("logs").display(),
        state_dir.join("logs").join("server.trace.ndjson").display(),
        t3_home.join("secrets").display(),
        t3_home.join("source").display(),
        source_section(&source),
    );
    std::fs::write(&context_path, context).map_err(|e| e.to_string())?;
    let seed = format!(
        "A T3 Code user is having a problem with their install and started this session from the T3 Code app.\n\nMachine facts (versions, OS, paths, server liveness) are in the triage context file:\n\n    {}\n\n{PLAYBOOK}",
        context_path.display()
    );
    std::fs::write(&prompt_path, seed).map_err(|e| e.to_string())?;
    Ok(json!({ "prompt": format!("Read {} and follow it. ", composer_file_link(&prompt_path)) }))
}

fn describe_client(client: Option<&Value>) -> String {
    let Some(client) = client else {
        return "an unknown client".into();
    };
    [
        client
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("an unknown client")
            .to_string(),
        client
            .get("appVersion")
            .and_then(Value::as_str)
            .map(|v| format!("version {v}"))
            .unwrap_or_default(),
        client
            .get("os")
            .and_then(Value::as_str)
            .map(|v| format!("on {v}"))
            .unwrap_or_default(),
        client
            .get("browser")
            .and_then(Value::as_str)
            .map(|v| format!("in {v}"))
            .unwrap_or_default(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ")
}

fn composer_file_link(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("triage-playbook.md");
    let dest = raw.replace('\\', "/");
    format!("[{name}]({dest})")
}

struct SourceClone {
    tag: &'static str,
    directory: Option<PathBuf>,
    reference: Option<String>,
    commit: Option<String>,
    reason: Option<String>,
}

fn start_source_clone(t3_home: &Path) -> SourceClone {
    let source_dir = t3_home.join("source");
    let _ = std::fs::create_dir_all(&source_dir);
    let version = env!("CARGO_PKG_VERSION");
    let listed = git_output(
        &source_dir,
        &[
            "ls-remote",
            REPO_URL,
            &format!("refs/tags/v{version}"),
            &format!("refs/tags/v{version}^{{}}"),
            "refs/heads/main",
        ],
        5,
    );
    let Some((reference, commit)) = listed
        .as_deref()
        .and_then(|out| pick_source_ref(out, version))
    else {
        return SourceClone {
            tag: "failed",
            directory: None,
            reference: None,
            commit: None,
            reason: Some("the repository listed neither the release tag nor main.".into()),
        };
    };
    let directory = source_dir.join(&commit);
    if directory.join(".git").exists() {
        let head = git_output(&directory, &["rev-parse", "HEAD"], 10).unwrap_or_default();
        if head.trim() == commit {
            return SourceClone {
                tag: "cloned",
                directory: Some(directory),
                reference: Some(reference),
                commit: Some(commit),
                reason: None,
            };
        }
        return SourceClone {
            tag: "failed",
            directory: Some(directory.clone()),
            reference: Some(reference),
            commit: Some(commit.clone()),
            reason: Some(format!(
                "{} exists but is not a complete checkout of {commit}. Remove it first.",
                directory.display()
            )),
        };
    }
    let mut cloning = CLONING.lock().unwrap();
    let set = cloning.get_or_insert_with(HashSet::new);
    if set.insert(commit.clone()) {
        let t3_home = t3_home.to_path_buf();
        let commit_clone = commit.clone();
        std::thread::spawn(move || {
            let _ = clone_source(&t3_home, &commit_clone);
            if let Some(set) = CLONING.lock().unwrap().as_mut() {
                set.remove(&commit_clone);
            }
        });
    }
    SourceClone {
        tag: "cloning",
        directory: Some(directory),
        reference: Some(reference),
        commit: Some(commit),
        reason: None,
    }
}

fn pick_source_ref(ls_remote: &str, version: &str) -> Option<(String, String)> {
    let mut commits = std::collections::HashMap::new();
    for line in ls_remote.lines() {
        let mut parts = line.split('\t');
        let Some(commit) = parts.next() else { continue };
        let Some(reference) = parts.next() else {
            continue;
        };
        commits.insert(reference.trim().to_string(), commit.trim().to_string());
    }
    let tag = format!("v{version}");
    if let Some(commit) = commits
        .get(&format!("refs/tags/{tag}^{{}}"))
        .or_else(|| commits.get(&format!("refs/tags/{tag}")))
    {
        return Some((tag, commit.clone()));
    }
    commits
        .get("refs/heads/main")
        .map(|commit| ("main".into(), commit.clone()))
}

fn clone_source(t3_home: &Path, commit: &str) -> Result<(), String> {
    let source_dir = t3_home.join("source");
    let staging_root = t3_home.join("source-staging");
    std::fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;
    let staging = staging_root.join(format!("clone-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let result = (|| {
        git_ok(&staging, &["init", "--quiet"], 10)?;
        git_ok(&staging, &["remote", "add", "origin", REPO_URL], 10)?;
        git_ok(
            &staging,
            &[
                "fetch",
                "--depth",
                "1",
                "--filter=blob:none",
                "origin",
                commit,
            ],
            600,
        )?;
        git_ok(&staging, &["checkout", "--quiet", "FETCH_HEAD"], 600)?;
        let dest = source_dir.join(commit);
        if dest.exists() {
            return Ok(());
        }
        std::fs::rename(&staging, &dest).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn source_section(clone: &SourceClone) -> String {
    if clone.tag == "failed" {
        return format!(
            "## Source\n\nThe server could not clone the source for its version ({}): {}\nClone it as step 4 describes.\n",
            env!("CARGO_PKG_VERSION"),
            clone.reason.as_deref().unwrap_or("unknown")
        );
    }
    let verb = if clone.tag == "cloned" {
        "The server cloned"
    } else {
        "The server is cloning"
    };
    let wait = if clone.tag == "cloned" {
        String::new()
    } else {
        "\nThe folder appears only when the clone is complete. Wait for it instead of cloning again.\n".into()
    };
    format!(
        "## Source\n\n{verb} the source for its own version ({}):\n\n    {}  ({}, commit {})\n{wait}",
        env!("CARGO_PKG_VERSION"),
        clone.directory.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        clone.reference.as_deref().unwrap_or("main"),
        clone.commit.as_deref().unwrap_or(""),
    )
}

fn git_ok(cwd: &Path, args: &[&str], timeout_secs: u64) -> Result<(), String> {
    git_output(cwd, args, timeout_secs)
        .map(|_| ())
        .ok_or_else(|| "git failed".into())
}

fn git_output(cwd: &Path, args: &[&str], timeout_secs: u64) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args).current_dir(cwd);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_ASKPASS", "");
    cmd.env("LANGUAGE", "C");
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = Vec::new();
                if let Some(mut pipe) = child.stdout.take() {
                    use std::io::Read;
                    let _ = pipe.read_to_end(&mut stdout);
                }
                return Some(String::from_utf8_lossy(&stdout).into_owned());
            }
            Ok(None) if started.elapsed() > std::time::Duration::from_secs(timeout_secs) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_session_files_and_prompt() {
        let dir = std::env::temp_dir().join(format!("rs3-triage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        let result = prepare(&dir, &json!({ "client": { "label": "Desktop" } })).unwrap();
        let prompt = result["prompt"].as_str().unwrap();
        assert!(prompt.contains("triage-playbook.md"));
        let triage_root = dir.join("userdata").join("triage");
        assert!(triage_root.is_dir());
        let session = std::fs::read_dir(&triage_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let context = std::fs::read_to_string(session.path().join("context.md")).unwrap();
        assert!(context.contains("## Source"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_release_tag_over_main() {
        let listed = "aaa\trefs/heads/main\nbbb\trefs/tags/v0.1.15\nccc\trefs/tags/v0.1.15^{}\n";
        assert_eq!(
            pick_source_ref(listed, "0.1.15"),
            Some(("v0.1.15".into(), "ccc".into()))
        );
    }
}
