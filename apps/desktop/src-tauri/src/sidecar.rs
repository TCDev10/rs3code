use rand::RngCore;
use serde::Serialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const READINESS_PATH: &str = "/.well-known/t3/environment";
const READINESS_TIMEOUT: Duration = Duration::from_secs(30);
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopBackendBootstrap {
    mode: &'static str,
    no_browser: bool,
    port: u16,
    t3_home: String,
    host: &'static str,
    desktop_bootstrap_token: String,
    shell_environment_prepared: bool,
    tailscale_serve_enabled: bool,
    tailscale_serve_port: u16,
}

pub struct SidecarState {
    pub port: u16,
    pub bootstrap_token: String,
    pub _log_path: PathBuf,
    child: Option<Child>,
}

impl SidecarState {
    pub fn base_http_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn base_ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    pub fn shutdown(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let pid = child.id();

        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }

        #[cfg(unix)]
        {
            // Send SIGTERM to the entire process group first so child agents/workers also exit.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    _ => break,
                }
            }
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SidecarState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn start_sidecar(app: &AppHandle, app_data_dir: &Path) -> Result<SidecarState, String> {
    let use_rust = env::var("RS3_SERVER")
        .map(|v| v.trim().eq_ignore_ascii_case("rust"))
        .unwrap_or(false);

    let server_entry = find_server_entry(app);
    let node_bin = if use_rust {
        None
    } else {
        Some(find_node_binary().ok_or_else(|| {
            "Node.js runtime not found. Install Node.js (>=22) and ensure `node` is on PATH, or set RS3CODE_NODE_PATH.".to_string()
        })?)
    };
    if !use_rust && server_entry.is_none() {
        return Err(
            "Built server sidecar (server/dist/bin.mjs) not found. Run `pnpm run build:desktop:sidecar` or set RS3CODE_SERVER_ENTRY.".to_string(),
        );
    }
    let rust_bin = if use_rust {
        Some(find_rust_server_binary(app).ok_or_else(|| {
            "Rust server binary (rs3-server) not found. Build crates/rs3-server or set RS3CODE_RUST_SERVER_PATH.".to_string()
        })?)
    } else {
        None
    };

    let port = pick_free_port()?;
    let bootstrap_token = generate_bootstrap_token();

    let logs_dir = app_data_dir.join("logs");
    fs::create_dir_all(&logs_dir).map_err(|err| {
        format!(
            "Failed to create logs directory {}: {err}",
            logs_dir.display()
        )
    })?;
    let log_path = logs_dir.join("server.log");
    let stdout_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|err| format!("Failed to open server log {}: {err}", log_path.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|err| format!("Failed to clone server log handle: {err}"))?;

    let t3_home = env::var("T3CODE_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| app_data_dir.join("t3-home").to_string_lossy().into_owned());
    fs::create_dir_all(&t3_home)
        .map_err(|err| format!("Failed to create t3Home directory {t3_home}: {err}"))?;

    let bootstrap = DesktopBackendBootstrap {
        mode: "desktop",
        no_browser: true,
        port,
        t3_home,
        host: "127.0.0.1",
        desktop_bootstrap_token: bootstrap_token.clone(),
        shell_environment_prepared: false,
        tailscale_serve_enabled: false,
        tailscale_serve_port: 443,
    };
    let mut bootstrap_line = serde_json::to_string(&bootstrap)
        .map_err(|err| format!("Failed to serialize server bootstrap envelope: {err}"))?;
    bootstrap_line.push('\n');

    let mut cmd = match (&rust_bin, &node_bin, &server_entry) {
        (Some(rust), _, _) => {
            let mut cmd = Command::new(rust);
            cmd.arg("--bootstrap-fd").arg("0");
            // The UI assets are staged with the TypeScript sidecar.
            if let Some(client) = server_entry
                .as_ref()
                .and_then(|e| e.parent())
                .map(|d| d.join("client"))
                .filter(|d| d.join("index.html").is_file())
            {
                cmd.env("RS3_STATIC_DIR", client);
            }
            cmd
        }
        (None, Some(node), Some(entry)) => {
            let mut cmd = Command::new(node);
            cmd.arg(entry).arg("--bootstrap-fd").arg("0");
            if let Some(entry_parent) = entry.parent().and_then(|p| p.parent()) {
                cmd.current_dir(entry_parent);
            }
            cmd
        }
        _ => return Err("No server backend selected.".to_string()),
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    let program_label = rust_bin
        .clone()
        .or_else(|| node_bin.clone())
        .unwrap_or_default();

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "Failed to spawn server sidecar ({}): {err}",
            program_label.display()
        )
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(bootstrap_line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|err| format!("Failed to write bootstrap envelope to sidecar stdin: {err}"))?;
    }

    let mut state = SidecarState {
        port,
        bootstrap_token,
        _log_path: log_path.clone(),
        child: Some(child),
    };

    if let Err(err) = wait_for_server_ready(&mut state) {
        state.shutdown();
        let tail = read_log_tail(&log_path, 25);
        if tail.is_empty() {
            return Err(err);
        }
        return Err(format!("{err}\n\nLast server log lines:\n{tail}"));
    }

    Ok(state)
}

fn find_node_binary() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RS3CODE_NODE_PATH") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }

    let binary_name = if cfg!(windows) { "node.exe" } else { "node" };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(binary_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let fallbacks: &[&str] = if cfg!(windows) {
        &[r"C:\Program Files\nodejs\node.exe"]
    } else if cfg!(target_os = "macos") {
        &[
            "/opt/homebrew/bin/node",
            "/usr/local/bin/node",
            "/usr/bin/node",
        ]
    } else {
        &["/usr/local/bin/node", "/usr/bin/node"]
    };

    for candidate in fallbacks {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }

    None
}

fn find_rust_server_binary(app: &AppHandle) -> Option<PathBuf> {
    let binary_name = if cfg!(windows) {
        "rs3-server.exe"
    } else {
        "rs3-server"
    };
    if let Ok(explicit) = env::var("RS3CODE_RUST_SERVER_PATH") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(binary_name));
        }
    }
    if let Ok(resource_dir) = app.path().resource_dir() {
        candidates.push(
            resource_dir
                .join("resources")
                .join("server")
                .join(binary_name),
        );
        candidates.push(resource_dir.join("server").join(binary_name));
        candidates.push(
            resource_dir
                .join("resources")
                .join("rust-server")
                .join(binary_name),
        );
        candidates.push(resource_dir.join("rust-server").join(binary_name));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for profile in ["release", "debug"] {
        candidates.push(
            manifest_dir
                .join("..")
                .join("..")
                .join("..")
                .join("crates")
                .join("rs3-server")
                .join("target")
                .join(profile)
                .join(binary_name),
        );
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn find_server_entry(app: &AppHandle) -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RS3CODE_SERVER_ENTRY") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        let candidates = [
            resource_dir
                .join("resources")
                .join("server")
                .join("dist")
                .join("bin.mjs"),
            resource_dir.join("server").join("dist").join("bin.mjs"),
        ];
        for candidate in candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Development fallback when running directly from the workspace.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dev_candidates = [
        manifest_dir
            .join("resources")
            .join("server")
            .join("dist")
            .join("bin.mjs"),
        manifest_dir
            .join("..")
            .join("..")
            .join("server")
            .join("dist")
            .join("bin.mjs"),
    ];
    dev_candidates.into_iter().find(|p| p.is_file())
}

fn pick_free_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| format!("Failed to bind ephemeral loopback port: {err}"))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("Failed to read bound loopback address: {err}"))?;
    Ok(addr.port())
}

fn generate_bootstrap_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn wait_for_server_ready(state: &mut SidecarState) -> Result<(), String> {
    let deadline = Instant::now() + READINESS_TIMEOUT;
    let addr = format!("127.0.0.1:{}", state.port);
    let request =
        format!("GET {READINESS_PATH} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");

    while Instant::now() < deadline {
        if let Some(child) = state.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "Server sidecar exited prematurely with status {status}."
                    ));
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(format!("Failed to poll server sidecar process: {err}"));
                }
            }
        }

        if let Ok(mut stream) = TcpStream::connect_timeout(
            &addr
                .parse()
                .map_err(|err| format!("Invalid loopback address {addr}: {err}"))?,
            Duration::from_millis(500),
        ) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            if stream.write_all(request.as_bytes()).is_ok() {
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf) {
                    let head = String::from_utf8_lossy(&buf[..n]);
                    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
                        return Ok(());
                    }
                }
            }
        }

        std::thread::sleep(READINESS_POLL_INTERVAL);
    }

    Err(format!(
        "Timed out after {}s waiting for server sidecar on http://{addr}{READINESS_PATH}.",
        READINESS_TIMEOUT.as_secs()
    ))
}

fn read_log_tail(log_path: &Path, max_lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(log_path) else {
        return String::new();
    };
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
