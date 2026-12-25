//! Process, PATH and HTTP helpers for provider probes and turns.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

pub struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

pub fn which(bin: &str) -> Option<PathBuf> {
    let path = Path::new(bin);
    if path.is_absolute() || bin.contains('/') || bin.contains('\\') {
        return path.is_file().then(|| path.to_path_buf());
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = dir.join(format!("{bin}.{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn parse_cli_version(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_start_matches('v');
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) && trimmed.contains('.') {
            let version: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '+')
                .collect();
            if version.contains('.') {
                return Some(version);
            }
        }
    }
    None
}

pub(super) fn command_for(bin: &str) -> Command {
    #[cfg(windows)]
    if let Some(path) = which(bin) {
        return Command::new(path);
    }
    Command::new(bin)
}

pub(super) fn spawn_turn(
    command: &mut Command,
) -> Result<(tokio::process::Child, crate::threads::TurnProcessTree), String> {
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Could not start the provider process.")?;
    match crate::threads::TurnProcessTree::attach(&child) {
        Ok(tree) => Ok((child, tree)),
        Err(_) => {
            let _ = child.start_kill();
            Err("Could not manage the provider process lifetime.".into())
        }
    }
}

pub async fn run_cmd(
    bin: &str,
    args: &[&str],
    cwd: Option<&Path>,
    extra_env: &[(&str, &str)],
    timeout_ms: u64,
) -> Result<CmdOut, String> {
    let mut cmd = command_for(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("missing:{bin}")
        } else {
            format!("cannot start {bin}: {e}")
        }
    })?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let collect = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))
            .map_err(|error| error.to_string())?;
        let status = child.wait().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(CmdOut {
            code: status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    };
    match timeout(Duration::from_millis(timeout_ms), collect).await {
        Ok(result) => result,
        Err(_) => Err(format!("{bin} timed out")),
    }
}

pub async fn http_get(
    url: &str,
    bearer: Option<&str>,
    timeout_ms: u64,
) -> Result<(u16, String), String> {
    http_request("GET", url, bearer, None, timeout_ms).await
}

async fn http_request(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<(u16, String), String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("-m")
        .arg(((timeout_ms / 1000).max(1)).to_string())
        .arg("-X")
        .arg(method)
        .arg("-w")
        .arg("\n%{http_code}")
        .arg("-H")
        .arg("Accept: application/json");
    if let Some(token) = bearer {
        cmd.arg("-H").arg(format!("Authorization: Bearer {token}"));
    }
    if let Some(body) = body {
        cmd.arg("-H")
            .arg("Content-Type: application/json")
            .arg("--data-binary")
            .arg(body.to_string());
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = timeout(Duration::from_millis(timeout_ms + 1000), cmd.output())
        .await
        .map_err(|_| "http request timed out".to_string())?
        .map_err(|e| format!("curl failed: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code) = text
        .rsplit_once('\n')
        .ok_or_else(|| "curl returned no status".to_string())?;
    let status: u16 = code.trim().parse().unwrap_or(0);
    if !output.status.success() && status == 0 {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(if err.trim().is_empty() {
            "http request failed".into()
        } else {
            err.trim().to_string()
        });
    }
    Ok((status, body.to_string()))
}

/// Bind a free localhost TCP port for a spawned provider server.
pub fn free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(listener.local_addr().map_err(|e| e.to_string())?.port())
}

pub async fn write_line(
    stdin: &mut (impl tokio::io::AsyncWrite + Unpin),
    line: &str,
) -> Result<(), String> {
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdin.write_all(b"\n").await.map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())
}
