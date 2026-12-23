use crate::codex_store::field;
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, Command};
use tokio::time::timeout;

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

pub(crate) struct Wire {
    child: Option<Child>,
    input: Box<dyn AsyncWrite + Unpin + Send>,
    output: Lines<BufReader<Box<dyn AsyncRead + Unpin + Send>>>,
    next_id: u64,
    pub buffered: VecDeque<Value>,
}

impl Wire {
    pub fn spawn(state: &AppState, instance: &str, cwd: &Path) -> Result<Self, String> {
        let settings = state.settings.current();
        let config = settings["providerInstances"][instance]
            .get("config")
            .unwrap_or(&settings["providers"]["codex"]);
        let binary = field(config, "binaryPath").trim();
        let binary = if binary.is_empty() { "codex" } else { binary };
        let launch_args = resolve_launch_args(field(config, "launchArgs"));
        let spawn = |command: &mut Command| {
            command
                .arg("app-server")
                .current_dir(cwd)
                .kill_on_drop(true);
            if !launch_args.iter().any(|arg| arg == "--strict-config") {
                command.args(["-c", "thread_unload_delay_secs=0"]);
            }
            command.args(&launch_args);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            command.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "T3 Code");
            if let Some(home) = ["shadowHomePath", "homePath"].into_iter().find_map(|key| {
                config[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            }) {
                command.env("CODEX_HOME", expand_home(home));
            }
            #[cfg(unix)]
            command.process_group(0);
            #[cfg(windows)]
            command.creation_flags(0x0800_0000);
            command.spawn()
        };
        let mut child = spawn(&mut Command::new(expand_home(binary)))
            .or_else(|err| {
                if cfg!(windows) && binary == "codex" && err.kind() == io::ErrorKind::NotFound {
                    spawn(Command::new("cmd.exe").args(["/D", "/C", "codex.cmd"]))
                } else {
                    Err(err)
                }
            })
            .map_err(|e| format!("Cannot start Codex app-server: {}", e.kind()))?;
        let input = child.stdin.take().ok_or("Codex stdin is unavailable")?;
        let output = child.stdout.take().ok_or("Codex stdout is unavailable")?;
        Ok(Self::new(Some(child), input, output))
    }

    fn new(
        child: Option<Child>,
        input: impl AsyncWrite + Send + Unpin + 'static,
        output: impl AsyncRead + Send + Unpin + 'static,
    ) -> Self {
        let output: Box<dyn AsyncRead + Unpin + Send> = Box::new(output);
        Self {
            child,
            input: Box::new(input),
            output: BufReader::new(output).lines(),
            next_id: 1,
            buffered: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn pair() -> (Self, tokio::io::DuplexStream) {
        let (adapter, peer) = tokio::io::duplex(128 * 1024);
        let (read, write) = tokio::io::split(adapter);
        (Self::new(None, write, read), peer)
    }

    pub async fn initialize(&mut self) -> Result<(), String> {
        self.call("initialize",json!({
            "clientInfo":{"name":"T3 Code","title":"T3 Code","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true}
        })).await?;
        self.send(json!({"method":"initialized"})).await
    }

    pub async fn send(&mut self, frame: Value) -> Result<(), String> {
        let mut bytes =
            serde_json::to_vec(&frame).map_err(|_| "Cannot encode Codex protocol frame")?;
        bytes.push(b'\n');
        timeout(REQUEST_TIMEOUT, self.input.write_all(&bytes))
            .await
            .map_err(|_| "Timed out writing to Codex")?
            .map_err(|_| "Codex input closed".into())
    }

    pub async fn next(&mut self) -> Result<Value, String> {
        loop {
            let line = self
                .output
                .next_line()
                .await
                .map_err(|_| "Cannot read Codex output")?
                .ok_or("Codex app-server exited")?;
            if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                if frame.is_object() {
                    return Ok(frame);
                }
            }
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.request(method, params).await?;
        timeout(REQUEST_TIMEOUT, async {
            loop {
                let frame = self.next().await?;
                if frame["id"] == json!(id) && frame.get("method").is_none() {
                    return result(frame, method);
                }
                if self.buffered.len() >= 4096 {
                    return Err(
                        "Codex sent too many frames before acknowledging its request".into(),
                    );
                }
                self.buffered.push_back(frame);
            }
        })
        .await
        .map_err(|_| format!("Codex did not answer {method}"))?
    }

    pub async fn stop(&mut self) {
        if let Some(child) = &mut self.child {
            if let Some(pid) = child.id() {
                let mut tree_kill = tree_kill_command(pid);
                tree_kill
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                let _ = timeout(Duration::from_secs(2), tree_kill.status()).await;
            }
            let _ = child.kill().await;
        }
        let _ = self.input.shutdown().await;
    }
}

pub(crate) fn result(frame: Value, method: &str) -> Result<Value, String> {
    frame.get("result").cloned().ok_or_else(|| {
        let code = frame["error"]["code"].as_i64();
        match code {
            Some(code) => format!("Codex rejected {method} ({code})"),
            None => format!("Codex did not return a result for {method}"),
        }
    })
}

#[cfg(windows)]
fn tree_kill_command(pid: u32) -> Command {
    let mut command = Command::new("taskkill.exe");
    command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(0x0800_0000);
    command
}

#[cfg(unix)]
fn tree_kill_command(pid: u32) -> Command {
    let mut command = Command::new("/bin/kill");
    command.args(["-KILL", "--", &format!("-{pid}")]);
    command
}

fn resolve_launch_args(configured: &str) -> Vec<String> {
    let override_args = std::env::var("T3CODE_CODEX_LAUNCH_ARGS").unwrap_or_default();
    let source = if !override_args.trim().is_empty() {
        override_args
    } else {
        configured.to_owned()
    };
    tokenize_cli_args(source.trim())
}

fn tokenize_cli_args(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                quoted = true;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.peek().copied() {
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(next);
                        chars.next();
                        continue;
                    }
                }
                current.push(ch);
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() || quoted {
                tokens.push(std::mem::take(&mut current));
                quoted = false;
            }
        } else if ch == '\\' {
            if let Some(next) = chars.peek().copied() {
                if next.is_whitespace() || next == '\'' || next == '"' {
                    current.push(next);
                    chars.next();
                    continue;
                }
            }
            current.push(ch);
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() || quoted {
        tokens.push(current);
    }
    tokens
}

fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    path.into()
}
