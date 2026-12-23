use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub(super) const DRIVER: &str = "claudeAgent";
const SESSION_ENV: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "ELECTRON_RUN_AS_NODE",
];

pub(super) fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_path(value: &str) -> PathBuf {
    if value == "~" {
        return home();
    }
    value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
        .map(|tail| home().join(tail))
        .unwrap_or_else(|| PathBuf::from(value))
}

#[derive(Clone, PartialEq)]
pub(super) struct Instance {
    pub id: String,
    pub config: Value,
    pub enabled: bool,
    pub usage_access: bool,
    pub label: String,
    pub accent: Option<String>,
    env: HashMap<String, Option<String>>,
}

impl Instance {
    pub fn from_settings(settings: &Value, id: &str) -> Option<Self> {
        let entry = &settings["providerInstances"][id];
        if if entry.is_null() {
            id != DRIVER
        } else {
            entry["driver"] != DRIVER
        } {
            return None;
        }
        let config = entry["config"].clone();
        let enabled = entry["enabled"]
            .as_bool()
            .or_else(|| config["enabled"].as_bool())
            .unwrap_or(true);
        let mut env = HashMap::new();
        if let Some(vars) = entry["environment"].as_array() {
            for var in vars {
                if let Some(name) = string(var, "name").filter(|n| !n.contains(['=', '\0'])) {
                    let name = if cfg!(windows) {
                        name.to_ascii_uppercase()
                    } else {
                        name.to_owned()
                    };
                    let value = if var["secret"].is_null() && var["valueRedacted"] != true {
                        var["value"].as_str().map(str::to_owned)
                    } else {
                        None
                    };
                    env.insert(name, value);
                }
            }
        }
        Some(Self {
            id: id.into(),
            config,
            enabled,
            usage_access: entry["usageAccess"] == "allowed",
            env,
            label: string(entry, "displayName").unwrap_or("Claude").into(),
            accent: string(entry, "accentColor").map(str::to_owned),
        })
    }

    pub fn all(settings: &Value) -> Vec<Self> {
        let mut ids = vec![DRIVER.to_owned()];
        if let Some(entries) = settings["providerInstances"].as_object() {
            ids.extend(entries.keys().filter(|id| id.as_str() != DRIVER).cloned());
        }
        ids.iter()
            .filter_map(|id| Self::from_settings(settings, id))
            .collect()
    }

    pub fn binary(&self) -> PathBuf {
        expand_path(string(&self.config, "binaryPath").unwrap_or("claude"))
    }

    fn env_value(&self, key: &str) -> Option<OsString> {
        self.env
            .get(key)
            .map(|v| v.as_ref().map(OsString::from))
            .unwrap_or_else(|| std::env::var_os(key))
    }

    pub fn has_custom_home(&self) -> bool {
        string(&self.config, "homePath").is_some()
            || self
                .env_value("CLAUDE_CONFIG_DIR")
                .is_some_and(|v| !v.is_empty())
    }
    pub fn explicit_oauth(&self) -> bool {
        self.env_value("CLAUDE_CODE_OAUTH_TOKEN")
            .is_some_and(|v| !v.is_empty())
    }
    pub fn config_dir(&self) -> PathBuf {
        let dir = string(&self.config, "homePath")
            .map(expand_path)
            .or_else(|| {
                self.env_value("CLAUDE_CONFIG_DIR")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| home().join(".claude"));
        std::path::absolute(&dir).unwrap_or(dir)
    }

    pub fn group(&self) -> String {
        let dir = self.config_dir();
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        format!("claude:home:{}", canonical.display())
    }

    pub fn auto_limit(&self, cwd: &Path) -> Option<&'static str> {
        let managed = if cfg!(windows) {
            PathBuf::from(r"C:\Program Files\ClaudeCode\managed-settings.json")
        } else if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode/managed-settings.json".into()
        } else {
            "/etc/claude-code/managed-settings.json".into()
        };
        [
            (managed, "managed-settings"),
            (self.config_dir().join("settings.json"), "user-settings"),
            (cwd.join(".claude/settings.json"), "project-settings"),
            (cwd.join(".claude/settings.local.json"), "project-settings"),
        ]
        .into_iter()
        .find_map(|(file, source)| {
            let value: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
            (value["disableAutoMode"] == "disable"
                || value["permissions"]["disableAutoMode"] == "disable")
                .then_some(source)
        })
    }

    pub fn command(&self, cwd: &Path) -> Command {
        let binary = self.binary();
        #[cfg(windows)]
        let (binary, entry) = resolve_windows(&binary, self.env_value("PATH"));
        let mut command = Command::new(binary);
        #[cfg(windows)]
        {
            if let Some(entry) = entry {
                command.arg(entry);
            }
            command.creation_flags(0x0800_0000);
        }
        command
            .current_dir(cwd)
            .kill_on_drop(true)
            .stderr(Stdio::null());
        for key in SESSION_ENV {
            command.env_remove(key);
        }
        command.env("CLAUDE_CODE_ENTRYPOINT", "t3-code");
        for (key, value) in &self.env {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        if string(&self.config, "homePath").is_some()
            || self
                .env_value("CLAUDE_CONFIG_DIR")
                .is_some_and(|v| !v.is_empty())
        {
            command.env("CLAUDE_CONFIG_DIR", self.config_dir());
        }
        command
    }

    pub async fn output(&self, args: &[&str]) -> Result<(bool, Vec<u8>), &'static str> {
        let mut child = self
            .command(&home())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| "Could not start Claude Code.")?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or("Claude Code has no output stream.")?
            .take(64 * 1024);
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut bytes = Vec::new();
            stdout
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| "Could not read Claude Code output.")?;
            drop(stdout);
            let status = child
                .wait()
                .await
                .map_err(|_| "Could not wait for Claude Code.")?;
            Ok((status.success(), bytes))
        })
        .await
        .map_err(|_| "Claude Code timed out.")?
    }

    pub async fn auth_status(&self) -> Option<Value> {
        let (ok, output) = self.output(&["auth", "status", "--json"]).await.ok()?;
        if !ok {
            return None;
        }
        let value: Value = serde_json::from_slice(&output).ok()?;
        value["loggedIn"].is_boolean().then_some(value)
    }
}

#[cfg(windows)]
fn resolve_windows(binary: &Path, path: Option<OsString>) -> (PathBuf, Option<PathBuf>) {
    let roots = if binary.components().count() > 1 {
        vec![binary
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()]
    } else {
        let mut roots: Vec<_> = path
            .as_ref()
            .into_iter()
            .flat_map(std::env::split_paths)
            .collect();
        roots.push(home().join(".local/bin"));
        roots
    };
    let name = Path::new(binary.file_name().unwrap_or_default());
    for root in roots {
        let candidate = root.join(name);
        if candidate
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && candidate.is_file()
        {
            return (candidate, None);
        }
        if candidate.extension().is_none() && candidate.with_extension("exe").is_file() {
            return (candidate.with_extension("exe"), None);
        }
        let shim = candidate.with_extension("cmd");
        if !shim.is_file() {
            continue;
        }
        let package = root.join("node_modules/@anthropic-ai/claude-code");
        for target in [
            package.join("bin/claude.exe"),
            root.join(
                "../Packages/Anthropic.ClaudeCode_Microsoft.Winget.Source_8wekyb3d8bbwe/claude.exe",
            ),
        ] {
            if target.is_file() {
                return (target, None);
            }
        }
        let js = package.join("cli.js");
        if js.is_file() {
            return (PathBuf::from("node.exe"), Some(js));
        }
    }
    (binary.to_path_buf(), None)
}

pub(super) struct Wire {
    pub child: Child,
    pub terminal: Option<Value>,
    pub stdin: ChildStdin,
    pub lines: Lines<BufReader<ChildStdout>>,
}

impl Wire {
    pub fn spawn(command: &mut Command) -> Result<Self, &'static str> {
        let mut child = command
            .args([
                "-p",
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--permission-prompt-tool",
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| "Could not start Claude Code.")?;
        let stdin = child
            .stdin
            .take()
            .ok_or("Claude Code has no input stream.")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("Claude Code has no output stream.")?;
        Ok(Self {
            child,
            terminal: None,
            stdin,
            lines: BufReader::new(stdout).lines(),
        })
    }

    pub async fn send(&mut self, value: &Value) -> Result<(), &'static str> {
        let mut bytes = value.to_string().into_bytes();
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|_| "Claude Code closed its input.")
    }

    pub async fn request(&mut self, id: &str, request: Value) -> Result<(), &'static str> {
        self.send(&json!({"type":"control_request","request_id":id,"request":request}))
            .await
    }

    pub async fn initialize(&mut self) -> Result<(), &'static str> {
        self.request(
            "initialize",
            json!({"subtype":"initialize","hooks":{},"sdkMcpServers":[]}),
        )
        .await
    }

    pub async fn response(&mut self, id: &str) -> Option<Value> {
        while let Ok(Some(line)) = self.lines.next_line().await {
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] == "result" {
                self.terminal = Some(frame);
                return None;
            }
            let response = &frame["response"];
            if frame["type"] == "control_response" && response["request_id"] == id {
                return (response["subtype"] == "success").then(|| response["response"].clone());
            }
        }
        None
    }
}
