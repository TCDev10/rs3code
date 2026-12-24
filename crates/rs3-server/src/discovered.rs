//! Local server discovery for `subscribeDiscoveredLocalServers`.
//!
//! Mirrors the TS preview port scanner: TCP listeners owned by a running terminal (or, off
//! Windows, by a running agent) are listed when they answer like a web server, plus any
//! configured preview URLs that answer. Snapshots are re-scanned every 3 seconds.

use crate::terminal::Terminals;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub host: String,
    pub port: u16,
    pub pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct TerminalOwner {
    pub thread_id: String,
    pub terminal_id: String,
    pub pid: u32,
}

pub fn terminal_owners(t: &Terminals) -> Vec<TerminalOwner> {
    let map = t.sessions.lock().unwrap();
    map.values()
        .filter_map(|s| {
            let s = s.lock().unwrap();
            if s.status != "running" {
                return None;
            }
            s.pid.map(|pid| TerminalOwner {
                thread_id: s.thread_id.clone(),
                terminal_id: s.terminal_id.clone(),
                pid,
            })
        })
        .collect()
}

fn split_host_port(addr: &str) -> Option<(String, u16)> {
    let (host, port) = addr.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Some((host.to_string(), port))
}

/// Parses `netstat -ano -p tcp` output (English and localized headers both work: the state
/// column is recognised by the listening socket having no remote peer).
pub fn parse_netstat(text: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 || !cols[0].eq_ignore_ascii_case("TCP") {
            continue;
        }
        let remote = cols[2];
        let listening = remote.ends_with(":0") || cols[3].eq_ignore_ascii_case("LISTENING");
        if !listening {
            continue;
        }
        let Some((host, port)) = split_host_port(cols[1]) else {
            continue;
        };
        let pid = cols.last().and_then(|p| p.parse::<u32>().ok());
        out.push(Listener { host, port, pid });
    }
    out
}

fn hex_ip_v4(hex: &str) -> Option<String> {
    let n = u32::from_str_radix(hex, 16).ok()?;
    let b = n.to_le_bytes();
    Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]))
}

fn hex_ip_v6(hex: &str) -> Option<String> {
    if hex.len() != 32 {
        return None;
    }
    let mut groups = Vec::new();
    for i in 0..4 {
        let n = u32::from_str_radix(&hex[i * 8..i * 8 + 8], 16).ok()?;
        let b = n.to_le_bytes();
        groups.push(u16::from_be_bytes([b[0], b[1]]));
        groups.push(u16::from_be_bytes([b[2], b[3]]));
    }
    // IPv4-mapped addresses show up as ::ffff:a.b.c.d.
    if groups[..5].iter().all(|g| *g == 0) && groups[5] == 0xffff {
        return Some(format!(
            "{}.{}.{}.{}",
            groups[6] >> 8,
            groups[6] & 0xff,
            groups[7] >> 8,
            groups[7] & 0xff
        ));
    }
    Some(
        groups
            .iter()
            .map(|g| format!("{g:x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6`. Inode owners are resolved separately.
pub fn parse_proc_net_tcp(text: &str, v6: bool) -> Vec<(Listener, u64)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 || cols[3] != "0A" {
            continue;
        }
        let Some((ip, port)) = cols[1].split_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port, 16) else {
            continue;
        };
        let host = if v6 { hex_ip_v6(ip) } else { hex_ip_v4(ip) };
        let Some(host) = host else { continue };
        let inode = cols[9].parse::<u64>().unwrap_or(0);
        out.push((
            Listener {
                host,
                port,
                pid: None,
            },
            inode,
        ));
    }
    out
}

#[cfg(target_os = "linux")]
fn linux_listeners() -> Vec<Listener> {
    let mut rows = Vec::new();
    for (path, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        if let Ok(text) = std::fs::read_to_string(path) {
            rows.extend(parse_proc_net_tcp(&text, v6));
        }
    }
    let wanted: HashSet<u64> = rows.iter().map(|r| r.1).collect();
    let mut inode_pid: HashMap<u64, u32> = HashMap::new();
    if let Ok(procs) = std::fs::read_dir("/proc") {
        for p in procs.flatten() {
            let name = p.file_name().to_string_lossy().into_owned();
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                if let Ok(target) = std::fs::read_link(fd.path()) {
                    let t = target.to_string_lossy();
                    if let Some(inode) =
                        t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']'))
                    {
                        if let Ok(inode) = inode.parse::<u64>() {
                            if wanted.contains(&inode) {
                                inode_pid.entry(inode).or_insert(pid);
                            }
                        }
                    }
                }
            }
        }
    }
    rows.into_iter()
        .map(|(mut l, inode)| {
            l.pid = inode_pid.get(&inode).copied();
            l
        })
        .collect()
}

async fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn listeners() -> Vec<Listener> {
    if cfg!(windows) {
        let text = command_output("netstat.exe", &["-ano", "-p", "tcp"])
            .await
            .unwrap_or_default();
        let mut all = parse_netstat(&text);
        if let Some(text6) = command_output("netstat.exe", &["-ano", "-p", "tcpv6"]).await {
            all.extend(parse_netstat(&text6));
        }
        all
    } else if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        {
            linux_listeners()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    } else {
        // macOS and other Unix hosts: lsof lists listening sockets with their owners.
        let text = command_output("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"])
            .await
            .unwrap_or_default();
        parse_lsof(&text)
    }
}

pub fn parse_lsof(text: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    let mut pid: Option<u32> = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.trim().parse().ok();
        } else if let Some(n) = line.strip_prefix('n') {
            let addr = n.split("->").next().unwrap_or(n).trim();
            if let Some((host, port)) = split_host_port(addr) {
                let host = if host == "*" {
                    "0.0.0.0".to_string()
                } else {
                    host
                };
                out.push(Listener { host, port, pid });
            }
        }
    }
    out
}

/// pid -> parent pid for every process on the host.
async fn process_parents() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    if cfg!(windows) {
        let text = command_output(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }",
            ],
        )
        .await
        .unwrap_or_default();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(Ok(pid)), Some(Ok(ppid))) = (
                it.next().map(str::parse::<u32>),
                it.next().map(str::parse::<u32>),
            ) {
                map.insert(pid, ppid);
            }
        }
    } else if cfg!(target_os = "linux") {
        if let Ok(procs) = std::fs::read_dir("/proc") {
            for p in procs.flatten() {
                let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(p.path().join("stat")) else {
                    continue;
                };
                // The command name may contain spaces; fields follow the closing parenthesis.
                let Some(rest) = stat.rsplit_once(')').map(|r| r.1) else {
                    continue;
                };
                if let Some(ppid) = rest
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    map.insert(pid, ppid);
                }
            }
        }
    } else {
        let text = command_output("ps", &["-axo", "pid=,ppid="])
            .await
            .unwrap_or_default();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(Ok(pid)), Some(Ok(ppid))) = (
                it.next().map(str::parse::<u32>),
                it.next().map(str::parse::<u32>),
            ) {
                map.insert(pid, ppid);
            }
        }
    }
    map
}

async fn process_names(pids: &HashSet<u32>) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    if pids.is_empty() {
        return names;
    }
    if cfg!(windows) {
        let text = command_output("tasklist.exe", &["/FO", "CSV", "/NH"])
            .await
            .unwrap_or_default();
        for line in text.lines() {
            let cols: Vec<&str> = line.trim().split("\",\"").collect();
            if cols.len() >= 2 {
                if let Ok(pid) = cols[1].trim_matches('"').parse::<u32>() {
                    if pids.contains(&pid) {
                        names.insert(pid, cols[0].trim_matches('"').to_string());
                    }
                }
            }
        }
    } else if cfg!(target_os = "linux") {
        for pid in pids {
            if let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                names.insert(*pid, name.trim().to_string());
            }
        }
    } else {
        let text = command_output("ps", &["-axo", "pid=,comm="])
            .await
            .unwrap_or_default();
        for line in text.lines() {
            let line = line.trim();
            if let Some((pid, comm)) = line.split_once(char::is_whitespace) {
                if let Ok(pid) = pid.parse::<u32>() {
                    if pids.contains(&pid) {
                        let base = comm.trim().rsplit('/').next().unwrap_or(comm).to_string();
                        names.insert(pid, base);
                    }
                }
            }
        }
    }
    names
}

/// Walks up from `pid` and returns the terminal that owns it, if any.
pub fn owner_of<'a>(
    pid: u32,
    parents: &HashMap<u32, u32>,
    owners: &'a [TerminalOwner],
) -> Option<&'a TerminalOwner> {
    let mut current = pid;
    for _ in 0..64 {
        if let Some(owner) = owners.iter().find(|o| o.pid == current) {
            return Some(owner);
        }
        match parents.get(&current) {
            Some(&pp) if pp != current && pp != 0 => current = pp,
            _ => return None,
        }
    }
    None
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

fn is_wildcard(host: &str) -> bool {
    host == "0.0.0.0" || host == "::" || host.is_empty()
}

fn url_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Sends a minimal HTTP request and treats any HTTP status line as a web server.
async fn probe(host: &str, port: u16, tls: bool) -> bool {
    if tls {
        // HTTPS listeners are accepted when the TCP connection opens; no TLS stack is linked.
        let target = if is_wildcard(host) {
            "127.0.0.1".to_string()
        } else {
            host.to_string()
        };
        return matches!(
            tokio::time::timeout(
                Duration::from_secs(1),
                tokio::net::TcpStream::connect((target.as_str(), port))
            )
            .await,
            Ok(Ok(_))
        );
    }
    let target = if is_wildcard(host) {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    };
    let fut = async {
        let mut stream = tokio::net::TcpStream::connect((target.as_str(), port))
            .await
            .ok()?;
        let req = format!("GET / HTTP/1.1\r\nHost: {target}:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 16];
        let n = stream.read(&mut buf).await.ok()?;
        Some(buf[..n].starts_with(b"HTTP/"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(1), fut).await,
        Ok(Some(true))
    )
}

struct ConfiguredUrl {
    scheme: String,
    host: String,
    port: u16,
    raw: String,
}

fn parse_configured(raw: &str) -> Option<ConfiguredUrl> {
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map(|r| r.1).unwrap_or(authority);
    let (host, port) = if authority.starts_with('[') {
        let (h, tail) = authority.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
        (h[1..].to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h.to_string(), p.parse().ok())
    } else {
        (authority.to_string(), None)
    };
    if !is_loopback(&host.to_ascii_lowercase()) {
        return None;
    }
    let port = port.unwrap_or(if scheme == "http" { 80 } else { 443 });
    Some(ConfiguredUrl {
        scheme,
        host,
        port,
        raw: raw.to_string(),
    })
}

const AGENT_THREAD_ENV: &str = "T3CODE_THREAD_ID";

fn parse_proc_environ_thread(raw: &[u8]) -> Option<String> {
    let prefix = format!("{AGENT_THREAD_ENV}=");
    for entry in raw.split(|b| *b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(value) = text.strip_prefix(&prefix) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn linux_cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

fn linux_stat(pid: u32) -> Option<(u32, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    Some((parent, group))
}

/// Thread id of a listener started by an agent, excluding the agent CLI itself.
fn agent_owner_of(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        let thread_id = parse_proc_environ_thread(&raw)?;
        if linux_cmdline(pid).contains("--remote-debugging-port=") {
            return None;
        }
        let server_pid = std::process::id();
        let (parent, group) = linux_stat(pid)?;
        if parent == server_pid {
            return None;
        }
        if group != pid {
            if let Some((leader_parent, _)) = linux_stat(group) {
                if leader_parent == server_pid {
                    return None;
                }
            }
        }
        Some(thread_id)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// One discovery scan. Returns the `DiscoveredLocalServerList` payload.
pub async fn scan(terminals: &Terminals, configured: &[String]) -> Value {
    let owners = terminal_owners(terminals);
    let configured: Vec<ConfiguredUrl> = configured
        .iter()
        .filter_map(|u| parse_configured(u))
        .collect();
    let enabled = std::env::var("T3CODE_PORT_DISCOVERY")
        .map(|v| v != "0")
        .unwrap_or(true);
    let mut servers: Vec<Value> = Vec::new();
    let mut seen: HashSet<u16> = HashSet::new();
    if enabled {
        let listeners = listeners().await;
        let parents = process_parents().await;
        let mut candidates: Vec<(Listener, Option<&TerminalOwner>, Option<String>)> = Vec::new();
        for l in listeners {
            if !(is_loopback(&l.host) || is_wildcard(&l.host)) {
                continue;
            }
            let Some(pid) = l.pid else { continue };
            if let Some(owner) = owner_of(pid, &parents, &owners) {
                candidates.push((l, Some(owner), None));
            } else if let Some(thread_id) = agent_owner_of(pid) {
                candidates.push((l, None, Some(thread_id)));
            }
        }
        let pids: HashSet<u32> = candidates.iter().filter_map(|c| c.0.pid).collect();
        let names = process_names(&pids).await;
        for (l, terminal, agent) in candidates {
            if seen.contains(&l.port) {
                continue;
            }
            if !probe(&l.host, l.port, false).await {
                continue;
            }
            seen.insert(l.port);
            let host = if is_wildcard(&l.host) {
                "127.0.0.1".to_string()
            } else {
                l.host.clone()
            };
            servers.push(json!({
                "host": host,
                "port": l.port,
                "url": format!("http://{}:{}", url_host(&host), l.port),
                "processName": l.pid.and_then(|p| names.get(&p).cloned()),
                "pid": l.pid,
                "terminal": terminal.map(|owner| json!({ "threadId": owner.thread_id, "terminalId": owner.terminal_id })),
                "agent": agent.map(|thread_id| json!({ "threadId": thread_id })),
            }));
        }
    }
    for c in &configured {
        if seen.contains(&c.port) {
            continue;
        }
        if probe(&c.host, c.port, c.scheme == "https").await {
            seen.insert(c.port);
            servers.push(json!({
                "host": c.host,
                "port": c.port,
                "url": c.raw,
                "processName": null,
                "pid": null,
                "terminal": null,
                "agent": null,
            }));
        }
    }
    servers.sort_by_key(|s| s["port"].as_u64().unwrap_or(0));
    let mut out =
        json!({ "servers": servers, "scannedAt": crate::auth::iso(crate::auth::now_ms()) });
    if !configured.is_empty() {
        out["configuredUrlProbing"] = json!(true);
    }
    out
}

fn process_group(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        linux_stat(pid).map(|(_, group)| group)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn process_table() -> HashMap<u32, (u32, u32)> {
    let mut table = HashMap::new();
    #[cfg(target_os = "linux")]
    {
        if let Ok(procs) = std::fs::read_dir("/proc") {
            for p in procs.flatten() {
                let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if let Some((parent, group)) = linux_stat(pid) {
                    table.insert(pid, (parent, group));
                }
            }
        }
    }
    table
}

/// Process group that can be signaled without hitting this server or an agent CLI.
pub fn stoppable_process_group(pid: u32, server_pid: u32) -> Option<u32> {
    let table = process_table();
    let group = table
        .get(&pid)
        .map(|r| r.1)
        .or_else(|| process_group(pid))?;
    if group <= 1 {
        return None;
    }
    let mut guarded = HashSet::from([server_pid]);
    let mut parent = table.get(&server_pid).map(|r| r.0);
    while let Some(p) = parent {
        if p <= 1 || !guarded.insert(p) {
            break;
        }
        parent = table.get(&p).map(|r| r.0);
    }
    for (member, (ppid, pgid)) in &table {
        if *pgid == group && (guarded.contains(member) || *ppid == server_pid) {
            return None;
        }
    }
    Some(group)
}

async fn signal_group(group: u32, signal: &str) -> Result<bool, String> {
    let status = tokio::process::Command::new("kill")
        .args([format!("-{signal}"), format!("-{group}")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|e| e.to_string())?;
    Ok(status.success())
}

/// Stops a listed local server. Windows is unsupported, matching the TS scanner.
pub async fn stop_server(terminals: &Terminals, pid: u32, port: u16) -> Result<(), String> {
    if cfg!(windows) {
        return Err("unsupported".into());
    }
    let snapshot = scan(terminals, &[]).await;
    let listed = snapshot
        .get("servers")
        .and_then(Value::as_array)
        .map(|servers| {
            servers.iter().any(|s| {
                s.get("pid").and_then(Value::as_u64) == Some(pid as u64)
                    && s.get("port").and_then(Value::as_u64) == Some(port as u64)
                    && (s.get("terminal").map(|v| !v.is_null()).unwrap_or(false)
                        || s.get("agent").map(|v| !v.is_null()).unwrap_or(false))
            })
        })
        .unwrap_or(false);
    if !listed {
        return Err("not-found".into());
    }
    let Some(group) = stoppable_process_group(pid, std::process::id()) else {
        return Err("shared-group".into());
    };
    if !signal_group(group, "TERM").await.unwrap_or(false) {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let table = process_table();
        if !table.values().any(|(_, pgid)| *pgid == group) {
            return Ok(());
        }
    }
    let _ = signal_group(group, "KILL").await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_netstat() {
        let text = "\nActive Connections\n\n  Proto  Local Address          Foreign Address        State           PID\n  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1200\n  TCP    127.0.0.1:5173         0.0.0.0:0              LISTENING       4242\n  TCP    127.0.0.1:5173         127.0.0.1:52000        ESTABLISHED     4242\n  TCP    [::]:8080              [::]:0                 LISTENING       77\n";
        let l = parse_netstat(text);
        assert_eq!(l.len(), 3);
        assert_eq!(
            l[1],
            Listener {
                host: "127.0.0.1".into(),
                port: 5173,
                pid: Some(4242)
            }
        );
        assert_eq!(
            l[2],
            Listener {
                host: "::".into(),
                port: 8080,
                pid: Some(77)
            }
        );
    }

    #[test]
    fn parses_proc_net_tcp() {
        let text = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 55555 1\n   1: 0100007F:C001 0100007F:0050 01 00000000:00000000 00:00000000 00000000  1000        0 55556 1\n";
        let l = parse_proc_net_tcp(text, false);
        assert_eq!(
            l,
            vec![(
                Listener {
                    host: "127.0.0.1".into(),
                    port: 8080,
                    pid: None
                },
                55555
            )]
        );
    }

    #[test]
    fn attributes_descendants_to_terminal() {
        let owners = vec![TerminalOwner {
            thread_id: "t".into(),
            terminal_id: "term".into(),
            pid: 10,
        }];
        let parents: HashMap<u32, u32> =
            [(30, 20), (20, 10), (10, 1), (99, 1)].into_iter().collect();
        assert_eq!(
            owner_of(30, &parents, &owners).map(|o| o.terminal_id.as_str()),
            Some("term")
        );
        assert!(owner_of(99, &parents, &owners).is_none());
    }

    #[test]
    fn configured_urls_must_be_loopback() {
        let c = parse_configured("http://localhost:3000/app").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("localhost", 3000));
        assert!(parse_configured("http://example.com:3000").is_none());
        assert_eq!(parse_configured("https://127.0.0.1").unwrap().port, 443);
    }

    #[test]
    fn parses_agent_thread_from_environ() {
        let raw = b"PATH=/bin\0T3CODE_THREAD_ID=thread-9\0HOME=/tmp\0";
        assert_eq!(parse_proc_environ_thread(raw).as_deref(), Some("thread-9"));
        assert!(parse_proc_environ_thread(b"PATH=/bin\0").is_none());
    }

    #[tokio::test]
    async fn stop_server_rejects_unknown_pid() {
        let terminals = Terminals::new();
        let err = stop_server(&terminals, 1, 9).await.unwrap_err();
        assert!(err == "not-found" || err == "unsupported" || err == "shared-group");
    }
}
