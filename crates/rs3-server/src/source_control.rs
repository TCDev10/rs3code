//! Source-control discovery, repository lookup/clone/publish, GitHub app sign-in and stars.

use crate::auth::now_ms;
use crate::state::AppState;
use crate::vcs;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::Arc;
use tokio::sync::oneshot;

pub struct PendingSignIn {
    pub host: String,
    pub device_code: String,
    pub interval_secs: u64,
    pub expires_at: i64,
    pub cancel: Option<oneshot::Sender<()>>,
    pub result: Arc<std::sync::Mutex<Option<Result<String, String>>>>,
}

fn option_none() -> Value {
    json!({ "_tag": "None" })
}

fn option_some(value: &str) -> Value {
    json!({ "_tag": "Some", "value": value })
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn run_cli(program: &str, args: &[&str]) -> vcs::GitOutput {
    match Command::new(program).args(args).output() {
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

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

fn vcs_item(kind: &str, label: &str, executable: &str, implemented: bool, hint: &str) -> Value {
    match which(executable) {
        Some(_) => {
            let version_args: &[&str] = if executable == "gt" {
                &["version"]
            } else {
                &["--version"]
            };
            let out = run_cli(executable, version_args);
            json!({
                "kind": kind,
                "label": label,
                "executable": executable,
                "implemented": implemented,
                "status": if out.ok { "available" } else { "missing" },
                "version": first_line(&out.stdout).or_else(|| first_line(&out.stderr)).map(|v| option_some(&v)).unwrap_or_else(option_none),
                "installHint": hint,
                "detail": option_none(),
            })
        }
        None => json!({
            "kind": kind,
            "label": label,
            "executable": executable,
            "implemented": implemented,
            "status": "missing",
            "version": option_none(),
            "installHint": hint,
            "detail": option_none(),
        }),
    }
}

fn unknown_auth(detail: &str) -> Value {
    json!({
        "status": "unknown",
        "account": option_none(),
        "host": option_none(),
        "detail": option_some(detail),
    })
}

fn unauth(detail: &str) -> Value {
    json!({
        "status": "unauthenticated",
        "account": option_none(),
        "host": option_none(),
        "detail": option_some(detail),
    })
}

fn auth_ok(account: Option<&str>, host: Option<&str>) -> Value {
    json!({
        "status": "authenticated",
        "account": account.map(option_some).unwrap_or_else(option_none),
        "host": host.map(option_some).unwrap_or_else(option_none),
        "detail": option_none(),
    })
}

fn github_auth() -> Value {
    let out = run_cli("gh", &["auth", "status", "--json", "hosts"]);
    if let Ok(parsed) = serde_json::from_str::<Value>(&out.stdout) {
        if let Some(hosts) = parsed.get("hosts").and_then(Value::as_object) {
            let mut accounts = Vec::new();
            let mut chosen = None;
            for (host, list) in hosts {
                if let Some(arr) = list.as_array() {
                    for account in arr {
                        let login = account.get("login").and_then(Value::as_str).unwrap_or("");
                        let active = account.get("active").and_then(Value::as_bool) == Some(true);
                        let authenticated =
                            account.get("state").and_then(Value::as_str) == Some("success");
                        if !login.is_empty() {
                            accounts.push(json!({
                                "host": host,
                                "account": login,
                                "active": active,
                                "authenticated": authenticated,
                            }));
                        }
                        if authenticated && (active || chosen.is_none()) {
                            chosen = Some((login.to_string(), host.clone()));
                        }
                    }
                }
            }
            if let Some((login, host)) = chosen {
                let mut auth = auth_ok(Some(&login), Some(&host));
                auth["accounts"] = json!(accounts);
                return auth;
            }
        }
    }
    if std::env::var("GH_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .is_some()
        || std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_some()
    {
        return auth_ok(None, Some("github.com"));
    }
    if out.ok {
        unknown_auth("GitHub CLI auth status could not be parsed.")
    } else {
        unauth("Run `gh auth login` to authenticate GitHub CLI.")
    }
}

fn cli_provider(
    kind: &str,
    label: &str,
    executable: &str,
    version_args: &[&str],
    auth_args: &[&str],
    hint: &str,
    parse_auth: fn(&vcs::GitOutput) -> Value,
) -> Value {
    if which(executable).is_none() {
        return json!({
            "kind": kind,
            "label": label,
            "executable": executable,
            "status": "missing",
            "version": option_none(),
            "installHint": hint,
            "detail": option_none(),
            "auth": unknown_auth(hint),
        });
    }
    let version = run_cli(executable, version_args);
    let auth = parse_auth(&run_cli(executable, auth_args));
    json!({
        "kind": kind,
        "label": label,
        "executable": executable,
        "status": if version.ok { "available" } else { "missing" },
        "version": first_line(&version.stdout).or_else(|| first_line(&version.stderr)).map(|v| option_some(&v)).unwrap_or_else(option_none),
        "installHint": hint,
        "detail": option_none(),
        "auth": auth,
    })
}

fn parse_generic_auth(out: &vcs::GitOutput) -> Value {
    let text = format!("{}\n{}", out.stdout, out.stderr);
    if out.ok {
        let account = first_line(&out.stdout);
        auth_ok(account.as_deref(), None)
    } else if text.to_lowercase().contains("not logged")
        || text.to_lowercase().contains("logged out")
    {
        unauth("Sign in with the host CLI.")
    } else {
        unauth(&first_line(&text).unwrap_or_else(|| "Not signed in.".into()))
    }
}

fn github_app_client_id() -> String {
    std::env::var("github_app_client_id")
        .or_else(|_| std::env::var("GITHUB_APP_CLIENT_ID"))
        .unwrap_or_default()
}

pub fn discover() -> Value {
    let app_sign_in = !github_app_client_id().is_empty();
    let mut github = cli_provider(
        "github",
        "GitHub",
        "gh",
        &["--version"],
        &["auth", "status", "--json", "hosts"],
        "Install the GitHub command-line tool (`gh`) via https://cli.github.com/ or your package manager (for example `brew install gh`).",
        |_| github_auth(),
    );
    if app_sign_in {
        github["appSignIn"] = json!(true);
    }
    json!({
        "versionControlSystems": [
            vcs_item("git", "Git", "git", true, "Install Git from https://git-scm.com/downloads or with your package manager."),
            vcs_item("jj", "Jujutsu", "jj", false, "Install Jujutsu with `brew install jj` or from https://github.com/jj-vcs/jj."),
        ],
        "sourceControlProviders": [
            github,
            cli_provider("gitlab", "GitLab", "glab", &["--version"], &["auth", "status"], "Install the GitLab command-line tool (`glab`) from https://gitlab.com/gitlab-org/cli or your package manager (for example `brew install glab`).", parse_generic_auth),
            cli_provider("forgejo", "Forgejo / Gitea", "gt", &["version"], &["auth", "status"], "Install `fj` 0.6 or later from https://codeberg.org/forgejo-contrib/forgejo-cli and run `fj --host <server-url> auth add-token`, or install `gt` 2.0 or later from https://gitea.com/gitea/cli and run `gt auth login --host <server-url>` for each Forgejo or Gitea server.", parse_generic_auth),
            cli_provider("azure-devops", "Azure DevOps", "az", &["--version"], &["account", "show", "--query", "user.name", "-o", "tsv"], "Install the Azure command-line tools (`az`), then enable Azure DevOps support with `az extension add --name azure-devops`.", parse_generic_auth),
            cli_provider("cursor-origin", "Cursor Origin", "origin", &["--version"], &["auth", "status", "--json"], "Install the Origin CLI with `curl -fsSL https://downloads.cursor.com/origin/install.sh | sh`, then run `origin auth login`.", parse_generic_auth),
            cli_provider("gitcafe", "GitCafe", "cafe", &["--version"], &["--host", "https://git.cafe/api", "auth", "status", "--json"], "Install the GitCafe CLI with `bun install -g @gitcafe/cli`, then run `cafe auth login --host https://git.cafe/api`, save a token in Settings, or set CAFE_TOKEN on the server.", parse_generic_auth),
            json!({
                "kind": "bitbucket",
                "label": "Bitbucket",
                "status": "available",
                "version": option_none(),
                "installHint": "Add a Bitbucket token in Settings → Source control & issues.",
                "detail": option_none(),
                "auth": unknown_auth("Add a Bitbucket token in Settings → Source control & issues."),
            }),
            cli_provider("tanstack-source", "TanStack Source", "src", &["--version"], &["auth", "status"], "Install the TanStack Source CLI, then sign in, save a token in Settings, or set SRC_TOKEN on the server.", parse_generic_auth),
        ],
    })
}

fn repo_error(provider: &str, operation: &str, detail: &str) -> String {
    format!("Source control repository operation {operation} failed for {provider}: {detail}")
}

pub fn lookup_repository(payload: &Value) -> Result<Value, String> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if provider.is_empty() || provider == "unknown" {
        return Err(repo_error(
            provider,
            "lookupRepository",
            "Choose a source control provider before continuing.",
        ));
    }
    if repository.is_empty() {
        return Err(repo_error(
            provider,
            "lookupRepository",
            "Enter a repository path before looking it up.",
        ));
    }
    match provider {
        "github" => {
            let out = run_cli(
                "gh",
                &[
                    "repo",
                    "view",
                    repository,
                    "--json",
                    "nameWithOwner,url,sshUrl",
                ],
            );
            if !out.ok {
                return Err(repo_error(
                    provider,
                    "lookupRepository",
                    &vcs::redact_credentials(&out.stderr),
                ));
            }
            let parsed: Value = serde_json::from_str(&out.stdout)
                .map_err(|e| repo_error(provider, "lookupRepository", &e.to_string()))?;
            Ok(json!({
                "provider": "github",
                "nameWithOwner": parsed.get("nameWithOwner"),
                "url": parsed.get("url"),
                "sshUrl": parsed.get("sshUrl"),
            }))
        }
        "gitlab" => {
            let encoded = repository.replace('/', "%2F");
            let out = run_cli("glab", &["api", &format!("projects/{encoded}")]);
            if !out.ok {
                return Err(repo_error(
                    provider,
                    "lookupRepository",
                    &vcs::redact_credentials(&out.stderr),
                ));
            }
            let parsed: Value = serde_json::from_str(&out.stdout)
                .map_err(|e| repo_error(provider, "lookupRepository", &e.to_string()))?;
            Ok(json!({
                "provider": "gitlab",
                "nameWithOwner": parsed.get("path_with_namespace").cloned().unwrap_or(json!(repository)),
                "url": parsed.get("http_url_to_repo").cloned().unwrap_or(json!("")),
                "sshUrl": parsed.get("ssh_url_to_repo").cloned().unwrap_or(json!("")),
            }))
        }
        other => Err(repo_error(
            other,
            "lookupRepository",
            "This provider cannot look up repositories yet.",
        )),
    }
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        format!("{home}/{rest}")
    } else {
        path.to_string()
    }
}

pub fn prepare_destination(destination: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return Err(repo_error(
            "unknown",
            "cloneRepository",
            "Choose a destination path before cloning.",
        ));
    }
    let path = std::path::PathBuf::from(expand_home(trimmed));
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    };
    if path.exists() {
        if !path.is_dir() {
            return Err(repo_error(
                "unknown",
                "cloneRepository",
                "Destination path already exists and is not a directory.",
            ));
        }
        let empty = std::fs::read_dir(&path)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(repo_error(
                "unknown",
                "cloneRepository",
                "Destination path already exists and is not empty.",
            ));
        }
    } else if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| repo_error("unknown", "cloneRepository", &e.to_string()))?;
    }
    Ok(path)
}

pub fn redact_remote_url(url: &str) -> String {
    vcs::redact_credentials(url)
}

pub struct PreparedClone {
    pub destination: std::path::PathBuf,
    pub remote_url: String,
    pub clone_url: String,
    pub repository: Value,
}

pub fn prepare_clone(payload: &Value) -> Result<PreparedClone, String> {
    let destination = prepare_destination(
        payload
            .get("destinationPath")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let mut repository = Value::Null;
    let mut remote_url = payload
        .get("remoteUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let (Some(provider), Some(repo)) = (
        payload.get("provider").and_then(Value::as_str),
        payload.get("repository").and_then(Value::as_str),
    ) {
        let looked = lookup_repository(&json!({ "provider": provider, "repository": repo }))?;
        let protocol = payload
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        remote_url = Some(if protocol == "https" {
            looked
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            looked
                .get("sshUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        });
        repository = looked;
    }
    let clone_url = remote_url.ok_or_else(|| {
        repo_error(
            "unknown",
            "cloneRepository",
            "Enter a repository path or clone URL before cloning.",
        )
    })?;
    Ok(PreparedClone {
        destination,
        remote_url: redact_remote_url(&clone_url),
        clone_url,
        repository,
    })
}

pub fn clone_repository(payload: &Value) -> Result<Value, String> {
    let prepared = prepare_clone(payload)?;
    clone_into(&prepared.destination, &prepared.clone_url, None)?;
    Ok(json!({
        "cwd": prepared.destination.to_string_lossy(),
        "remoteUrl": prepared.remote_url,
        "repository": prepared.repository,
    }))
}

pub fn clone_into(
    destination: &std::path::Path,
    clone_url: &str,
    mut on_progress: Option<&mut dyn FnMut(&str)>,
) -> Result<(), String> {
    clone_into_cancellable(
        destination,
        clone_url,
        on_progress.as_mut().map(|cb| cb as &mut dyn FnMut(&str)),
        None,
    )
}

pub fn clone_into_cancellable(
    destination: &std::path::Path,
    clone_url: &str,
    mut on_progress: Option<&mut dyn FnMut(&str)>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    let parent = destination.parent().unwrap_or(destination);
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let mut cmd = Command::new("git");
    cmd.args(["clone", "--progress", "--", clone_url, name])
        .current_dir(parent)
        .env("GIT_PROGRESS_DELAY", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LANGUAGE", "C")
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| repo_error("unknown", "cloneRepository", &e.to_string()))?;
    if let Some(mut stderr) = child.stderr.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if cancel
                .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(false)
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            match stderr.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    if byte[0] == b'\r' || byte[0] == b'\n' {
                        if !buf.is_empty() {
                            let line = String::from_utf8_lossy(&buf).into_owned();
                            if let Some(cb) = on_progress.as_mut() {
                                cb(&line);
                            }
                            buf.clear();
                        }
                    } else {
                        buf.push(byte[0]);
                    }
                }
                Err(_) => break,
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if cancel
        .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(false)
    {
        return Err("cancelled".into());
    }
    if !status.success() {
        return Err(repo_error(
            "unknown",
            "cloneRepository",
            "The repository could not be cloned.",
        ));
    }
    Ok(())
}

pub fn discard_clone(destination: &std::path::Path) -> Result<(), String> {
    if !destination.exists() {
        std::fs::create_dir_all(destination).ok();
        return Ok(());
    }
    let entries: Vec<_> = std::fs::read_dir(destination)
        .map(|d| d.flatten().collect())
        .unwrap_or_default();
    if !entries.is_empty() && !destination.join(".git").exists() {
        return Err(repo_error(
            "unknown",
            "discardClone",
            "Destination path contains files that are not from the clone.",
        ));
    }
    let _ = std::fs::remove_dir_all(destination);
    std::fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn publish_repository(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let visibility = payload
        .get("visibility")
        .and_then(Value::as_str)
        .unwrap_or("private");
    let remote_name = payload
        .get("remoteName")
        .and_then(Value::as_str)
        .unwrap_or("origin");
    if provider != "github" {
        return Err(repo_error(
            provider,
            "publishRepository",
            "Publishing is implemented for GitHub.",
        ));
    }
    let mut args = vec![
        "repo",
        "create",
        repository,
        "--source",
        cwd,
        "--remote",
        remote_name,
    ];
    if visibility == "private" {
        args.push("--private");
    } else {
        args.push("--public");
    }
    let created = run_cli("gh", &args);
    if !created.ok {
        return Err(repo_error(
            provider,
            "publishRepository",
            &vcs::redact_credentials(&created.stderr),
        ));
    }
    let looked = lookup_repository(&json!({ "provider": "github", "repository": repository }))
        .unwrap_or(json!({
            "provider": "github",
            "nameWithOwner": repository,
            "url": format!("https://github.com/{repository}"),
            "sshUrl": format!("git@github.com:{repository}.git"),
        }));
    let has_head = vcs::run_git(cwd, &["rev-parse", "--verify", "HEAD"]).ok;
    let branch = vcs::current_branch(cwd).unwrap_or_else(|| "main".into());
    if !has_head {
        return Ok(json!({
            "repository": looked,
            "remoteName": remote_name,
            "remoteUrl": looked.get("url"),
            "branch": branch,
            "status": "remote_added",
        }));
    }
    let protocol = payload
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let remote_url = if protocol == "https" {
        looked
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        looked
            .get("sshUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let _ = vcs::run_git(cwd, &["remote", "set-url", remote_name, &remote_url]);
    let push = vcs::run_git(cwd, &["push", "-u", remote_name, "HEAD"]);
    if !push.ok {
        return Err(repo_error(
            provider,
            "publishRepository",
            "Created the repository, but the push failed.",
        ));
    }
    Ok(json!({
        "repository": looked,
        "remoteName": remote_name,
        "remoteUrl": redact_remote_url(&remote_url),
        "branch": branch,
        "status": "pushed",
    }))
}

fn sign_in_error(provider: &str, host: &str, reason: &str, detail: &str) -> String {
    format!("{detail} [{provider} {host} {reason}]")
}

pub fn sign_in_start(state: &AppState, payload: &Value) -> Result<Value, String> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("github.com");
    if provider != "github" {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            &format!("This server cannot sign in to {provider}. Use a token or the host's CLI."),
        ));
    }
    let client_id = github_app_client_id();
    if client_id.is_empty() {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            "GitHub app sign-in is not configured on this server.",
        ));
    }
    if host != "github.com" {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            "GitHub app sign-in only works on github.com.",
        ));
    }
    let response = ureq::post(&format!("https://{host}/login/device/code"))
        .set("Accept", "application/json")
        .send_form(&[("client_id", client_id.as_str())])
        .map_err(|_| {
            sign_in_error(
                provider,
                host,
                "failed",
                "The server could not reach GitHub to start the sign-in.",
            )
        })?;
    let body: Value = response
        .into_json()
        .map_err(|e| sign_in_error(provider, host, "failed", &e.to_string()))?;
    let user_code = body
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            sign_in_error(
                provider,
                host,
                "failed",
                "GitHub would not start the sign-in.",
            )
        })?;
    let verification = body
        .get("verification_uri")
        .and_then(Value::as_str)
        .unwrap_or("https://github.com/login/device");
    let device_code = body
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(900);
    let interval = body.get("interval").and_then(Value::as_u64).unwrap_or(5);
    let expires_at = now_ms() + expires_in * 1000;
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let result = Arc::new(std::sync::Mutex::new(None));
    state.git.sign_ins.lock().unwrap().insert(
        host.to_string(),
        PendingSignIn {
            host: host.to_string(),
            device_code: device_code.clone(),
            interval_secs: interval,
            expires_at,
            cancel: Some(cancel_tx),
            result: result.clone(),
        },
    );
    let client_id_poll = client_id.clone();
    let host_poll = host.to_string();
    tokio::spawn(async move {
        poll_device_flow(
            host_poll,
            client_id_poll,
            device_code,
            interval,
            expires_at,
            cancel_rx,
            result,
        )
        .await;
    });
    Ok(json!({
        "userCode": user_code,
        "verificationUri": verification,
        "expiresAt": expires_at,
    }))
}

async fn poll_device_flow(
    host: String,
    client_id: String,
    device_code: String,
    interval: u64,
    expires_at: i64,
    mut cancel: oneshot::Receiver<()>,
    result: Arc<std::sync::Mutex<Option<Result<String, String>>>>,
) {
    loop {
        if now_ms() > expires_at {
            *result.lock().unwrap() = Some(Err(sign_in_error(
                "github",
                &host,
                "expired",
                "The sign-in code expired. Start again.",
            )));
            return;
        }
        tokio::select! {
            _ = &mut cancel => {
                *result.lock().unwrap() = Some(Err(sign_in_error("github", &host, "cancelled", "The sign-in was cancelled.")));
                return;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1))) => {}
        }
        let host2 = host.clone();
        let client_id2 = client_id.clone();
        let device_code2 = device_code.clone();
        let poll = tokio::task::spawn_blocking(move || {
            ureq::post(&format!("https://{host2}/login/oauth/access_token"))
                .set("Accept", "application/json")
                .send_form(&[
                    ("client_id", client_id2.as_str()),
                    ("device_code", device_code2.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .ok()
                .and_then(|r| r.into_json::<Value>().ok())
        })
        .await
        .ok()
        .flatten();
        let Some(body) = poll else { continue };
        if let Some(token) = body.get("access_token").and_then(Value::as_str) {
            let token = token.to_string();
            let account = tokio::task::spawn_blocking({
                let token = token.clone();
                move || {
                    ureq::get("https://api.github.com/user")
                        .set("Authorization", &format!("Bearer {token}"))
                        .set("User-Agent", "rs3-server")
                        .set("Accept", "application/json")
                        .call()
                        .ok()
                        .and_then(|r| r.into_json::<Value>().ok())
                        .and_then(|v| v.get("login").and_then(Value::as_str).map(str::to_owned))
                }
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "github".into());
            *result.lock().unwrap() = Some(Ok(account));
            return;
        }
        match body.get("error").and_then(Value::as_str) {
            Some("authorization_pending") | Some("slow_down") | None => {}
            Some("expired_token") => {
                *result.lock().unwrap() = Some(Err(sign_in_error(
                    "github",
                    &host,
                    "expired",
                    "The sign-in code expired. Start again.",
                )));
                return;
            }
            Some("access_denied") => {
                *result.lock().unwrap() = Some(Err(sign_in_error(
                    "github",
                    &host,
                    "denied",
                    "The sign-in was cancelled on GitHub.",
                )));
                return;
            }
            Some(other) => {
                *result.lock().unwrap() =
                    Some(Err(sign_in_error("github", &host, "failed", other)));
                return;
            }
        }
    }
}

pub async fn sign_in_wait(state: &AppState, payload: &Value) -> Result<Value, String> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
    if provider != "github" || github_app_client_id().is_empty() {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            &format!("This server cannot sign in to {provider}. Use a token or the host's CLI."),
        ));
    }
    let result = {
        let sign_ins = state.git.sign_ins.lock().unwrap();
        sign_ins.get(host).map(|p| p.result.clone())
    };
    let Some(result) = result else {
        return Err(sign_in_error(
            provider,
            host,
            "not-started",
            "No sign-in is in progress. Start again.",
        ));
    };
    loop {
        if let Some(done) = result.lock().unwrap().clone() {
            return match done {
                Ok(account) => Ok(json!({ "account": account })),
                Err(err) => Err(err),
            };
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

pub fn sign_in_cancel(state: &AppState, payload: &Value) -> Result<Value, String> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
    if provider != "github" || github_app_client_id().is_empty() {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            &format!("This server cannot sign in to {provider}. Use a token or the host's CLI."),
        ));
    }
    let mut sign_ins = state.git.sign_ins.lock().unwrap();
    if let Some(pending) = sign_ins.get_mut(host) {
        if let Some(tx) = pending.cancel.take() {
            let _ = tx.send(());
        }
        Ok(Value::Null)
    } else {
        Err(sign_in_error(
            provider,
            host,
            "not-started",
            "No sign-in is in progress. Start again.",
        ))
    }
}

pub fn app_access(payload: &Value) -> Value {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    if provider != "github" || github_app_client_id().is_empty() {
        return json!({ "status": "signed-out" });
    }
    json!({ "status": "signed-out" })
}

fn starred_path(repository: &str) -> Option<String> {
    let parts: Vec<&str> = repository.split('/').collect();
    if parts.len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && *p != "." && *p != "..")
    {
        Some(format!("user/starred/{}/{}", parts[0], parts[1]))
    } else {
        None
    }
}

pub fn starred(payload: &Value) -> bool {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or("");
    if provider != "github" {
        return false;
    }
    let Some(path) = starred_path(repository) else {
        return false;
    };
    run_cli("gh", &["api", "-i", &path]).stdout.contains("204")
}

pub fn star(payload: &Value) -> bool {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or("");
    if provider != "github" {
        return false;
    }
    let Some(path) = starred_path(repository) else {
        return false;
    };
    run_cli("gh", &["api", "-X", "PUT", "-i", &path]).ok
}

fn valid_publish_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
}

fn parse_remote_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Ok(parsed) = url::Url::parse(trimmed) {
        return parsed.host_str().map(str::to_lowercase);
    }
    // SCP-like git@host:owner/repo.git
    if let Some((_, rest)) = trimmed.split_once('@') {
        if let Some((host, _)) = rest.split_once(':') {
            let host = host.trim().to_lowercase();
            return valid_publish_host(&host).then_some(host);
        }
    }
    None
}

/// `sourceControl.publishHost` (T3 Code v0.1.17), matching Ferrum `source_control_lookup::publish_host`.
pub fn publish_host(payload: &Value) -> Value {
    let provider = payload["provider"].as_str().unwrap_or_default();
    if provider != "gitlab" {
        return json!({ "host": Value::Null });
    }
    let cwd = payload["cwd"].as_str().unwrap_or_default();
    let git = crate::vcs::run_git(cwd, &["remote", "-v"]);
    if !git.ok {
        return json!({ "host": Value::Null });
    }
    let host = if git.stdout.trim().is_empty() {
        let config = run_cli("glab", &["config", "get", "host"]);
        if !config.ok {
            None
        } else {
            let h = config.stdout.trim();
            if h.is_empty() {
                Some("gitlab.com".to_owned())
            } else {
                valid_publish_host(h).then(|| h.to_owned())
            }
        }
    } else {
        let mut hosts = std::collections::BTreeSet::new();
        for line in git.stdout.lines() {
            if let Some(remote) = line.split_whitespace().nth(1) {
                if let Some(h) = parse_remote_host(remote) {
                    hosts.insert(h);
                }
            }
        }
        if hosts.len() == 1 {
            hosts.into_iter().next()
        } else {
            None
        }
    };
    json!({ "host": host })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_lists_git() {
        let result = discover();
        let vcs = result["versionControlSystems"].as_array().unwrap();
        assert!(vcs
            .iter()
            .any(|v| v["kind"] == "git" && v["status"] == "available"));
        assert!(result["sourceControlProviders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["kind"] == "github"));
    }

    #[test]
    fn publish_host_parses_gitlab_remotes_and_ignores_github() {
        assert_eq!(
            publish_host(&json!({ "provider": "github", "cwd": "." })),
            json!({ "host": null })
        );
        assert_eq!(
            parse_remote_host("https://gitlab.example.com/group/repo.git").as_deref(),
            Some("gitlab.example.com")
        );
        assert_eq!(
            parse_remote_host("git@gitlab.com:group/repo.git").as_deref(),
            Some("gitlab.com")
        );
    }

    #[test]
    fn clones_a_local_repository() {
        let src = std::env::temp_dir().join(format!("rs3-src-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&src).unwrap();
        let cwd = src.to_str().unwrap();
        assert!(crate::vcs::run_git(cwd, &["init"]).ok);
        assert!(crate::vcs::run_git(cwd, &["config", "user.email", "test@example.com"]).ok);
        assert!(crate::vcs::run_git(cwd, &["config", "user.name", "Test"]).ok);
        std::fs::write(src.join("README.md"), "hello\n").unwrap();
        assert!(crate::vcs::run_git(cwd, &["add", "README.md"]).ok);
        assert!(crate::vcs::run_git(cwd, &["commit", "-m", "init"]).ok);
        let dest = std::env::temp_dir().join(format!("rs3-clone-{}", uuid::Uuid::new_v4()));
        let result = clone_repository(&json!({
            "remoteUrl": src.to_str().unwrap(),
            "destinationPath": dest.to_str().unwrap(),
        }))
        .unwrap();
        assert_eq!(result["cwd"], dest.to_str().unwrap());
        assert!(dest.join(".git").exists());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn destination_rejects_nonempty() {
        let dir = std::env::temp_dir().join(format!("rs3-dest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        let err = prepare_destination(dir.to_str().unwrap()).unwrap_err();
        assert!(err.contains("not empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
