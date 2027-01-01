use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHostEntry {
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

struct TunnelEntry {
    local_port: u16,
    remote_port: u16,
    child: Child,
}

#[derive(Default)]
pub struct SshTunnelManager {
    tunnels: HashMap<String, TunnelEntry>,
}

fn ssh_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.map(|h| h.join(".ssh").join("config"))
}

pub fn discover_hosts() -> Vec<SshHostEntry> {
    let Some(path) = ssh_config_path() else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };

    let mut hosts: Vec<SshHostEntry> = Vec::new();
    let mut current: Option<SshHostEntry> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let rest: String = parts.collect::<Vec<_>>().join(" ");
        if key.eq_ignore_ascii_case("Host") {
            if let Some(entry) = current.take() {
                hosts.push(entry);
            }
            let first = rest.split_whitespace().next().unwrap_or("");
            if !first.is_empty() && !first.contains('*') && !first.contains('?') {
                current = Some(SshHostEntry {
                    alias: first.to_string(),
                    host_name: None,
                    user: None,
                    port: None,
                });
            }
        } else if let Some(entry) = current.as_mut() {
            if key.eq_ignore_ascii_case("HostName") {
                entry.host_name = Some(rest);
            } else if key.eq_ignore_ascii_case("User") {
                entry.user = Some(rest);
            } else if key.eq_ignore_ascii_case("Port") {
                entry.port = rest.parse::<u16>().ok();
            }
        }
    }
    if let Some(entry) = current.take() {
        hosts.push(entry);
    }
    hosts
}

pub fn resolve_host(host: &str) -> Result<Value, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("SSH host cannot be empty".to_string());
    }
    if let Some(found) = discover_hosts().into_iter().find(|h| h.alias == trimmed) {
        return Ok(json!({
            "host": found.alias,
            "hostName": found.host_name.unwrap_or_else(|| trimmed.to_string()),
            "user": found.user,
            "port": found.port.unwrap_or(22),
        }));
    }
    Ok(json!({
        "host": trimmed,
        "hostName": trimmed,
        "user": Value::Null,
        "port": 22,
    }))
}

fn pick_ephemeral_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| format!("Failed to allocate local SSH tunnel port: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("Failed to read allocated SSH tunnel port: {err}"))?
        .port();
    Ok(port)
}

impl SshTunnelManager {
    pub fn ensure_tunnel(&mut self, host: &str, remote_port: u16) -> Result<Value, String> {
        let key = format!("{host}:{remote_port}");
        if let Some(entry) = self.tunnels.get_mut(&key) {
            if matches!(entry.child.try_wait(), Ok(None)) {
                return Ok(json!({
                    "id": key,
                    "host": host,
                    "localPort": entry.local_port,
                    "remotePort": entry.remote_port,
                    "httpBaseUrl": format!("http://127.0.0.1:{}", entry.local_port),
                    "wsBaseUrl": format!("ws://127.0.0.1:{}", entry.local_port),
                }));
            }
            self.tunnels.remove(&key);
        }

        let local_port = pick_ephemeral_port()?;
        let forward = format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}");
        let child = Command::new("ssh")
            .args([
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-L",
                &forward,
                host,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("Failed to start ssh tunnel for {host}: {err}"))?;

        self.tunnels.insert(
            key.clone(),
            TunnelEntry {
                local_port,
                remote_port,
                child,
            },
        );
        Ok(json!({
            "id": key,
            "host": host,
            "localPort": local_port,
            "remotePort": remote_port,
            "httpBaseUrl": format!("http://127.0.0.1:{local_port}"),
            "wsBaseUrl": format!("ws://127.0.0.1:{local_port}"),
        }))
    }

    pub fn release_tunnel(&mut self, id: &str) {
        if let Some(mut entry) = self.tunnels.remove(id) {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
    }

    pub fn shutdown_all(&mut self) {
        for (_, mut entry) in self.tunnels.drain() {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
    }
}
