//! Host, process, trace and resource telemetry diagnostics.

use crate::auth::{iso, now_ms};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use sysinfo::{Disks, ProcessesToUpdate, System};
use tokio::sync::broadcast;

const SAMPLE_INTERVAL_MS: u64 = 1_000;
const MAX_HISTORY_WINDOW_MS: u64 = 60 * 60_000;
const TRACE_MAX_FILES: usize = 10;
const SLOW_SPAN_MS: f64 = 1_000.0;
const TOP_LIMIT: usize = 10;
const RECENT_LIMIT: usize = 20;

#[derive(Clone)]
struct SampledProcess {
    pid: u32,
    start_time_ms: u64,
    ppid: u32,
    name: String,
    command: String,
    status: String,
    cpu_percent: f64,
    cpu_time_ms: u64,
    rss: u64,
    virtual_bytes: u64,
    run_time_ms: u64,
    category: &'static str,
    depth: u32,
    child_pids: Vec<u32>,
}

struct HistorySample {
    at_ms: i64,
    processes: Vec<SampledProcess>,
}

pub struct Diagnostics {
    pub t3_home: PathBuf,
    samples: Mutex<Vec<HistorySample>>,
    latest: Mutex<Value>,
    pub changes: broadcast::Sender<Value>,
    last_cpu: Mutex<Option<(Instant, u64, u64)>>,
}

impl Diagnostics {
    pub fn new(t3_home: PathBuf) -> Self {
        let (changes, _) = broadcast::channel(32);
        let this = Self {
            t3_home,
            samples: Mutex::new(Vec::new()),
            latest: Mutex::new(json!(null)),
            changes,
            last_cpu: Mutex::new(None),
        };
        this.refresh();
        this
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.t3_home.join("userdata").join("logs")
    }

    pub fn trace_path(&self) -> PathBuf {
        self.logs_dir().join("server.trace.ndjson")
    }

    pub fn refresh(&self) -> Value {
        let processes = collect_processes();
        let snapshot = telemetry_snapshot(&processes);
        {
            let mut samples = self.samples.lock().unwrap();
            samples.push(HistorySample {
                at_ms: now_ms(),
                processes: processes.clone(),
            });
            let cutoff = now_ms() - MAX_HISTORY_WINDOW_MS as i64;
            samples.retain(|s| s.at_ms >= cutoff);
        }
        *self.latest.lock().unwrap() = snapshot.clone();
        let _ = self.changes.send(snapshot.clone());
        snapshot
    }

    pub fn latest(&self) -> Value {
        let current = self.latest.lock().unwrap().clone();
        if current.is_null() {
            self.refresh()
        } else {
            current
        }
    }

    pub fn retry(&self) -> Value {
        let snapshot = self.refresh();
        json!({ "accepted": true, "snapshot": snapshot })
    }

    pub fn host_resources(&self) -> Value {
        host_resources(&self.t3_home, &self.last_cpu)
    }

    pub fn process_diagnostics(&self) -> Value {
        let snapshot = self.refresh();
        let processes: Vec<Value> = snapshot
            .get("processes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| can_signal(p.get("category").and_then(Value::as_str).unwrap_or("")))
            .map(|p| {
                json!({
                    "pid": p["identity"]["pid"],
                    "startTimeMs": p["identity"]["startTimeMs"],
                    "ppid": p["ppid"],
                    "pgid": none(),
                    "status": p["status"],
                    "cpuPercent": p["cpuPercent"],
                    "rssBytes": p["residentBytes"],
                    "elapsed": format_elapsed(p["runTimeMs"].as_u64().unwrap_or(0)),
                    "command": nonempty(p["command"].as_str(), p["name"].as_str()),
                    "depth": p["depth"].as_u64().unwrap_or(0).saturating_sub(1),
                    "childPids": p["childPids"],
                })
            })
            .collect();
        let total_rss: u64 = processes
            .iter()
            .map(|p| p["rssBytes"].as_u64().unwrap_or(0))
            .sum();
        let total_cpu: f64 = processes
            .iter()
            .map(|p| p["cpuPercent"].as_f64().unwrap_or(0.0))
            .sum();
        json!({
            "serverPid": std::process::id(),
            "readAt": iso(now_ms()),
            "processCount": processes.len(),
            "totalRssBytes": total_rss,
            "totalCpuPercent": total_cpu,
            "processes": processes,
            "error": none(),
        })
    }

    pub fn signal_process(&self, input: &Value) -> Value {
        let pid = input.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let start = input
            .get("startTimeMs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let signal = input
            .get("signal")
            .and_then(Value::as_str)
            .unwrap_or("SIGTERM");
        let fail = |message: &str| {
            json!({
                "pid": pid.max(1),
                "signal": signal,
                "signaled": false,
                "message": some(json!(message)),
            })
        };
        if pid == std::process::id() {
            return fail("Refusing to signal the T3 server process.");
        }
        let snapshot = self.refresh();
        let selected = snapshot
            .get("processes")
            .and_then(Value::as_array)
            .and_then(|procs| {
                procs.iter().find(|p| {
                    p["identity"]["pid"].as_u64() == Some(pid as u64)
                        && p["identity"]["startTimeMs"].as_u64() == Some(start)
                })
            });
        let Some(selected) = selected else {
            return fail(&format!(
                "Process {pid} no longer matches the selected process identity."
            ));
        };
        if !can_signal(
            selected
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ) {
            return fail(&format!(
                "Process {pid} is not a signalable T3 backend descendant."
            ));
        }
        match kill_pid(pid, signal) {
            Ok(()) => json!({
                "pid": pid,
                "signal": signal,
                "signaled": true,
                "message": none(),
            }),
            Err(err) => fail(&err),
        }
    }

    pub fn process_history(&self, input: &Value) -> Value {
        let history = self.resource_history(input);
        let top: Vec<Value> = history["topProcesses"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| is_legacy_backend(p.get("category").and_then(Value::as_str).unwrap_or("")))
            .map(|p| {
                json!({
                    "processKey": format!("{}:{}", p["identity"]["pid"], p["identity"]["startTimeMs"]),
                    "pid": p["identity"]["pid"],
                    "ppid": p["ppid"],
                    "command": nonempty(p["command"].as_str(), p["name"].as_str()),
                    "depth": p["depth"],
                    "isServerRoot": p["category"] == "server",
                    "firstSeenAt": p["firstSeenAt"],
                    "lastSeenAt": p["lastSeenAt"],
                    "currentCpuPercent": p["currentCpuPercent"],
                    "avgCpuPercent": p["avgCpuPercent"],
                    "maxCpuPercent": p["maxCpuPercent"],
                    "cpuSecondsApprox": p["cpuTimeMs"].as_u64().unwrap_or(0) as f64 / 1000.0,
                    "currentRssBytes": p["currentRssBytes"],
                    "maxRssBytes": p["peakRssBytes"],
                    "sampleCount": p["sampleCount"],
                })
            })
            .collect();
        let cpu_seconds: f64 = top
            .iter()
            .map(|p| p["cpuSecondsApprox"].as_f64().unwrap_or(0.0))
            .sum();
        json!({
            "readAt": history["readAt"],
            "windowMs": history["windowMs"],
            "bucketMs": history["bucketMs"],
            "sampleIntervalMs": history["sampleIntervalMs"],
            "retainedSampleCount": history["retainedSampleCount"],
            "totalCpuSecondsApprox": cpu_seconds,
            "buckets": history["buckets"].as_array().cloned().unwrap_or_default().into_iter().map(|b| json!({
                "startedAt": b["startedAt"],
                "endedAt": b["endedAt"],
                "avgCpuPercent": b["avgCpuPercent"],
                "maxCpuPercent": b["maxCpuPercent"],
                "maxRssBytes": b["maxRssBytes"],
                "maxProcessCount": b["maxProcessCount"],
            })).collect::<Vec<_>>(),
            "topProcesses": top,
            "error": none(),
        })
    }

    pub fn resource_history(&self, input: &Value) -> Value {
        let window_ms = input
            .get("windowMs")
            .and_then(Value::as_u64)
            .unwrap_or(60_000)
            .clamp(1_000, MAX_HISTORY_WINDOW_MS);
        let bucket_ms = input
            .get("bucketMs")
            .and_then(Value::as_u64)
            .unwrap_or(5_000)
            .clamp(1_000, window_ms);
        let since = input.get("sinceTimestamp").and_then(Value::as_i64);
        let now = now_ms();
        let samples = self.samples.lock().unwrap();
        let window_start = now - window_ms as i64;
        let in_window: Vec<&HistorySample> =
            samples.iter().filter(|s| s.at_ms >= window_start).collect();
        let mut buckets = Vec::new();
        let mut start = window_start;
        while start < now {
            let end = (start + bucket_ms as i64).min(now);
            if since.map(|s| end >= s).unwrap_or(true) {
                let slice: Vec<&&HistorySample> = in_window
                    .iter()
                    .filter(|s| s.at_ms >= start && s.at_ms < end)
                    .collect();
                let count = slice.len().max(1) as f64;
                let avg_cpu = slice.iter().map(|s| total_cpu(&s.processes)).sum::<f64>() / count;
                let max_cpu = slice
                    .iter()
                    .map(|s| total_cpu(&s.processes))
                    .fold(0.0, f64::max);
                let max_rss = slice
                    .iter()
                    .map(|s| total_rss(&s.processes))
                    .max()
                    .unwrap_or(0);
                let max_count = slice
                    .iter()
                    .map(|s| s.processes.len() as u64)
                    .max()
                    .unwrap_or(0);
                buckets.push(json!({
                    "startedAt": iso(start),
                    "endedAt": iso(end),
                    "avgCpuPercent": avg_cpu,
                    "maxCpuPercent": max_cpu,
                    "maxRssBytes": max_rss,
                    "ioReadBytes": 0,
                    "ioWriteBytes": 0,
                    "maxProcessCount": max_count,
                }));
            }
            start = end;
        }
        let mut by_key: HashMap<String, Vec<&SampledProcess>> = HashMap::new();
        for sample in &in_window {
            for proc in &sample.processes {
                by_key
                    .entry(format!("{}:{}", proc.pid, proc.start_time_ms))
                    .or_default()
                    .push(proc);
            }
        }
        let mut top: Vec<Value> = by_key
            .into_iter()
            .map(|(_, procs)| {
                let last = procs.last().unwrap();
                let first = procs.first().unwrap();
                let avg_cpu = procs.iter().map(|p| p.cpu_percent).sum::<f64>() / procs.len() as f64;
                let max_cpu = procs.iter().map(|p| p.cpu_percent).fold(0.0, f64::max);
                let peak = procs.iter().map(|p| p.rss).max().unwrap_or(0);
                json!({
                    "identity": { "pid": last.pid, "startTimeMs": last.start_time_ms },
                    "ppid": last.ppid,
                    "depth": last.depth,
                    "name": last.name,
                    "command": last.command,
                    "category": last.category,
                    "firstSeenAt": iso(now),
                    "lastSeenAt": iso(now),
                    "currentCpuPercent": last.cpu_percent,
                    "avgCpuPercent": avg_cpu,
                    "maxCpuPercent": max_cpu,
                    "cpuTimeMs": last.cpu_time_ms,
                    "currentRssBytes": last.rss,
                    "peakRssBytes": peak,
                    "ioReadBytes": 0,
                    "ioWriteBytes": 0,
                    "ioSemantics": "unavailable",
                    "sampleCount": procs.len(),
                    "_first": first.pid,
                })
            })
            .collect();
        top.sort_by(|a, b| {
            b["peakRssBytes"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["peakRssBytes"].as_u64().unwrap_or(0))
        });
        top.truncate(20);
        json!({
            "readAt": iso(now),
            "windowMs": window_ms,
            "bucketMs": bucket_ms,
            "sampleIntervalMs": SAMPLE_INTERVAL_MS,
            "retainedSampleCount": in_window.len(),
            "buckets": buckets,
            "topProcesses": top,
            "health": self.latest()["health"].clone(),
            "incremental": since.is_some(),
        })
    }

    pub fn trace_diagnostics(&self) -> Value {
        read_trace_diagnostics(&self.trace_path(), TRACE_MAX_FILES)
    }

    pub fn check_otlp(&self, input: &Value, settings: &Value) -> Value {
        check_otlp_endpoint(input, settings)
    }

    pub fn record_browser_traces(&self, body: &Value) {
        let path = self.trace_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Some(spans) = body.get("resourceSpans").and_then(Value::as_array) {
            for resource in spans {
                if let Some(scopes) = resource.get("scopeSpans").and_then(Value::as_array) {
                    for scope in scopes {
                        if let Some(list) = scope.get("spans").and_then(Value::as_array) {
                            for span in list {
                                let start = span
                                    .get("startTimeUnixNano")
                                    .and_then(Value::as_str)
                                    .unwrap_or("0");
                                let end = span
                                    .get("endTimeUnixNano")
                                    .and_then(Value::as_str)
                                    .unwrap_or(start);
                                let duration = nano_delta_ms(start, end);
                                let line = json!({
                                    "name": span.get("name").and_then(Value::as_str).unwrap_or("browser.span"),
                                    "traceId": span.get("traceId").and_then(Value::as_str).unwrap_or("0"),
                                    "spanId": span.get("spanId").and_then(Value::as_str).unwrap_or("0"),
                                    "startTimeUnixNano": start,
                                    "endTimeUnixNano": end,
                                    "durationMs": duration,
                                    "attributes": span.get("attributes").cloned().unwrap_or(json!({})),
                                });
                                let _ = append_line(&path, &line.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn none() -> Value {
    json!({ "_tag": "None" })
}

pub fn some(value: Value) -> Value {
    json!({ "_tag": "Some", "value": value })
}

fn nonempty<'a>(a: Option<&'a str>, b: Option<&'a str>) -> &'a str {
    a.filter(|s| !s.is_empty())
        .or(b.filter(|s| !s.is_empty()))
        .unwrap_or("unknown")
}

fn can_signal(category: &str) -> bool {
    matches!(category, "server-child" | "provider-root" | "terminal-root")
}

fn is_legacy_backend(category: &str) -> bool {
    matches!(
        category,
        "server" | "server-child" | "provider-root" | "terminal-root"
    )
}

fn format_elapsed(run_time_ms: u64) -> String {
    let total = run_time_ms / 1000;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn collect_processes() -> Vec<SampledProcess> {
    let Ok(mut sys) = System::new() else {
        return Vec::new();
    };
    sys.refresh_processes(ProcessesToUpdate::All, true);
    std::thread::sleep(Duration::from_millis(50));
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let self_pid = std::process::id();
    let mut by_pid: HashMap<u32, (u32, String, String, String, f64, u64, u64, u64, u64, u64)> =
        HashMap::new();
    for (pid, process) in sys.processes() {
        let pid = pid.as_u32();
        let ppid = process.parent().map(|p| p.as_u32()).unwrap_or(0);
        let name = process.name().to_string_lossy().into_owned();
        let command = process
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let status = format!("{:?}", process.status());
        by_pid.insert(
            pid,
            (
                ppid,
                name,
                if command.is_empty() {
                    process.name().to_string_lossy().into_owned()
                } else {
                    command
                },
                status,
                process.cpu_usage() as f64,
                (process.accumulated_cpu_time() as u64),
                process.memory(),
                process.virtual_memory(),
                process.run_time().saturating_mul(1000),
                process.start_time().saturating_mul(1000),
            ),
        );
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, (ppid, ..)) in &by_pid {
        children.entry(*ppid).or_default().push(*pid);
    }
    let mut descendants = HashSet::new();
    descendants.insert(self_pid);
    let mut stack = vec![self_pid];
    while let Some(pid) = stack.pop() {
        if let Some(kids) = children.get(&pid) {
            for kid in kids {
                if descendants.insert(*kid) {
                    stack.push(*kid);
                }
            }
        }
    }
    let mut out = Vec::new();
    for pid in descendants {
        let Some((ppid, name, command, status, cpu, cpu_time, rss, virt, run, start)) =
            by_pid.get(&pid)
        else {
            continue;
        };
        let category = categorize(pid, self_pid, name, command);
        let depth = depth_of(pid, self_pid, &by_pid);
        out.push(SampledProcess {
            pid,
            start_time_ms: *start,
            ppid: *ppid,
            name: name.clone(),
            command: command.clone(),
            status: status.clone(),
            cpu_percent: *cpu,
            cpu_time_ms: *cpu_time,
            rss: *rss,
            virtual_bytes: *virt,
            run_time_ms: *run,
            category,
            depth,
            child_pids: children.get(&pid).cloned().unwrap_or_default(),
        });
    }
    out.sort_by_key(|p| (p.depth, p.pid));
    out
}

fn depth_of(
    pid: u32,
    root: u32,
    by_pid: &HashMap<u32, (u32, String, String, String, f64, u64, u64, u64, u64, u64)>,
) -> u32 {
    let mut depth = 0;
    let mut current = pid;
    while current != root && depth < 64 {
        let Some((ppid, ..)) = by_pid.get(&current) else {
            break;
        };
        current = *ppid;
        depth += 1;
    }
    depth
}

fn categorize(pid: u32, self_pid: u32, name: &str, command: &str) -> &'static str {
    if pid == self_pid {
        return "server";
    }
    let hay = format!("{} {}", name, command).to_lowercase();
    if hay.contains("claude")
        || hay.contains("codex")
        || hay.contains("cursor")
        || hay.contains("opencode")
    {
        "provider-root"
    } else if hay.contains("pwsh")
        || hay.contains("powershell")
        || hay.contains("cmd.exe")
        || hay.contains("bash")
    {
        "terminal-root"
    } else {
        "server-child"
    }
}

fn total_cpu(processes: &[SampledProcess]) -> f64 {
    processes.iter().map(|p| p.cpu_percent).sum()
}

fn total_rss(processes: &[SampledProcess]) -> u64 {
    processes.iter().map(|p| p.rss).sum()
}

fn telemetry_snapshot(processes: &[SampledProcess]) -> Value {
    let now = iso(now_ms());
    let items: Vec<Value> = processes
        .iter()
        .map(|p| {
            json!({
                "identity": { "pid": p.pid, "startTimeMs": p.start_time_ms },
                "ppid": p.ppid,
                "childPids": p.child_pids,
                "depth": p.depth,
                "name": p.name,
                "command": p.command,
                "status": p.status,
                "category": p.category,
                "cpuPercent": p.cpu_percent,
                "cpuTimeMs": p.cpu_time_ms,
                "residentBytes": p.rss,
                "peakResidentBytes": p.rss,
                "virtualBytes": p.virtual_bytes,
                "ioReadBytes": 0,
                "ioWriteBytes": 0,
                "ioReadBytesPerSecond": 0.0,
                "ioWriteBytesPerSecond": 0.0,
                "ioSemantics": "unavailable",
                "runTimeMs": p.run_time_ms,
                "firstSeenAt": now,
                "lastSeenAt": now,
            })
        })
        .collect();
    let aggregate = |filter: fn(&SampledProcess) -> bool| {
        let group: Vec<&SampledProcess> = processes.iter().filter(|p| filter(p)).collect();
        json!({
            "processCount": group.len(),
            "currentCpuPercent": group.iter().map(|p| p.cpu_percent).sum::<f64>(),
            "cpuTimeMs": group.iter().map(|p| p.cpu_time_ms).sum::<u64>(),
            "currentRssBytes": group.iter().map(|p| p.rss).sum::<u64>(),
            "peakRssBytes": group.iter().map(|p| p.rss).sum::<u64>(),
            "ioReadBytes": 0,
            "ioWriteBytes": 0,
            "ioReadBytesPerSecond": 0.0,
            "ioWriteBytesPerSecond": 0.0,
            "processStarts": 0,
            "processExits": 0,
        })
    };
    json!({
        "readAt": now,
        "sampleIntervalMs": SAMPLE_INTERVAL_MS,
        "processes": items,
        "groups": {
            "backend": aggregate(|p| is_legacy_backend(p.category)),
            "electron": aggregate(|_| false),
            "monitor": aggregate(|_| false),
            "allT3": aggregate(|_| true),
        },
        "power": {
            "source": if cfg!(windows) { "node-windows" } else { "unknown" },
            "idle": "unknown",
            "idleSeconds": null,
            "locked": "unknown",
            "suspended": false,
            "onBattery": "unknown",
            "lowPowerMode": "unknown",
            "thermalState": "unknown",
            "stale": true,
            "updatedAt": now,
        },
        "speedLimitPercent": none(),
        "attribution": { "readAt": now, "entries": [] },
        "health": {
            "native": { "status": "healthy", "lastSampleAt": some(json!(now)), "lastError": none() },
            "desktop": { "status": "unavailable", "lastSampleAt": none(), "lastError": none() },
            "sidecarVersion": none(),
            "sidecarPid": none(),
            "restartCount": 0,
            "collectionDurationMicros": 0,
            "scannedProcessCount": processes.len(),
            "retainedProcessCount": processes.len(),
            "inaccessibleProcessCount": 0,
        }
    })
}

fn host_resources(t3_home: &Path, last_cpu: &Mutex<Option<(Instant, u64, u64)>>) -> Value {
    let Ok(mut sys) = System::new() else {
        return json!({
            "sampledAt": now_ms().max(0) as u64,
            "cpuUtilization": null,
            "cpuCount": 0,
            "availableMemoryBytes": 0,
            "totalMemoryBytes": 0,
            "diskFreeBytes": null,
            "diskTotalBytes": null,
            "disks": [],
        });
    };
    sys.refresh_memory();
    sys.refresh_cpu_all();
    std::thread::sleep(Duration::from_millis(200));
    sys.refresh_cpu_all();
    let cpu_count = sys.cpus().len() as u64;
    let mut idle = 0u64;
    let mut total = 0u64;
    for cpu in sys.cpus() {
        let usage = cpu.usage();
        total += 100;
        idle += (100.0_f32 - usage).max(0.0) as u64;
    }
    let utilization = {
        let mut prev = last_cpu.lock().unwrap();
        let now = Instant::now();
        let value = if let Some((at, prev_idle, prev_total)) = *prev {
            let dt = now.duration_since(at).as_millis();
            if dt > 0 && total > prev_total {
                Some(
                    ((total - prev_total - (idle.saturating_sub(prev_idle))) as f64
                        / (total - prev_total) as f64)
                        .clamp(0.0, 1.0),
                )
            } else {
                Some((sys.global_cpu_usage() as f64 / 100.0).clamp(0.0, 1.0))
            }
        } else {
            Some((sys.global_cpu_usage() as f64 / 100.0).clamp(0.0, 1.0))
        };
        *prev = Some((now, idle, total));
        value
    };
    let mut disk_list = Vec::new();
    let mut disk_free = None;
    let mut disk_total = None;
    let home = t3_home.to_string_lossy().to_lowercase();
    if let Ok(disks) = Disks::new_with_refreshed_list() {
        for disk in &disks {
            let mount = disk.mount_point().to_string_lossy().into_owned();
            let is_t3 = home.starts_with(&mount.to_lowercase())
                || (cfg!(windows)
                    && home.starts_with(&mount.to_lowercase().trim_end_matches('\\').to_string()));
            if is_t3 && disk_free.is_none() {
                disk_free = Some(disk.available_space());
                disk_total = Some(disk.total_space());
            }
            let mut entry = json!({
                "mount": mount,
                "freeBytes": disk.available_space(),
                "totalBytes": disk.total_space(),
            });
            let name = disk.name().to_string_lossy();
            if !name.is_empty() && name != mount {
                entry["label"] = json!(name);
            }
            if is_t3 {
                entry["isT3Storage"] = json!(true);
            }
            disk_list.push(entry);
        }
    }
    json!({
        "sampledAt": now_ms().max(0) as u64,
        "cpuUtilization": utilization,
        "cpuCount": cpu_count,
        "availableMemoryBytes": sys.available_memory(),
        "totalMemoryBytes": sys.total_memory(),
        "diskFreeBytes": disk_free,
        "diskTotalBytes": disk_total,
        "disks": disk_list,
    })
}

fn kill_pid(pid: u32, signal: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("taskkill");
        if signal == "SIGKILL" {
            cmd.args(["/PID", &pid.to_string(), "/F"]);
        } else {
            cmd.args(["/PID", &pid.to_string()]);
        }
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    #[cfg(not(windows))]
    {
        let sig = if signal == "SIGKILL" { "KILL" } else { "INT" };
        let status = std::process::Command::new("kill")
            .args(["-s", sig, &pid.to_string()])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("Failed to signal process {pid}."))
        }
    }
}

fn rotated_trace_paths(trace: &Path, max_files: usize) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for i in (1..=max_files).rev() {
        paths.push(PathBuf::from(format!("{}.{}", trace.display(), i)));
    }
    paths.push(trace.to_path_buf());
    paths
}

fn nano_to_iso(value: &str) -> Option<String> {
    let n: u128 = value.parse().ok()?;
    let ms = (n / 1_000_000) as i64;
    Some(iso(ms))
}

fn nano_delta_ms(start: &str, end: &str) -> f64 {
    let s: u128 = start.parse().unwrap_or(0);
    let e: u128 = end.parse().unwrap_or(s);
    e.saturating_sub(s) as f64 / 1_000_000.0
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

pub fn read_trace_diagnostics(trace: &Path, max_files: usize) -> Value {
    let paths = rotated_trace_paths(trace, max_files);
    let scanned: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let mut found = false;
    let mut parse_errors = 0u64;
    let mut record_count = 0u64;
    let mut failure_count = 0u64;
    let mut interruption_count = 0u64;
    let mut slow_count = 0u64;
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;
    let mut spans: HashMap<String, (u64, u64, f64, f64)> = HashMap::new();
    let mut slowest: Vec<Value> = Vec::new();
    let mut latest_failures: Vec<Value> = Vec::new();
    let mut failures: HashMap<String, Value> = HashMap::new();
    let mut logs: Vec<Value> = Vec::new();
    let mut log_counts: Map<String, Value> = Map::new();

    for path in &paths {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        found = true;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                parse_errors += 1;
                continue;
            };
            let Some(name) = parsed
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                parse_errors += 1;
                continue;
            };
            let Some(trace_id) = parsed
                .get("traceId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                parse_errors += 1;
                continue;
            };
            let Some(span_id) = parsed
                .get("spanId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                parse_errors += 1;
                continue;
            };
            let Some(duration) = parsed.get("durationMs").and_then(Value::as_f64) else {
                parse_errors += 1;
                continue;
            };
            let Some(ended) = parsed
                .get("endTimeUnixNano")
                .and_then(Value::as_str)
                .and_then(nano_to_iso)
            else {
                parse_errors += 1;
                continue;
            };
            let started = parsed
                .get("startTimeUnixNano")
                .and_then(Value::as_str)
                .and_then(nano_to_iso);
            record_count += 1;
            if let Some(started) = started {
                first = Some(match first {
                    Some(cur) if cur < started => cur,
                    _ => started,
                });
            }
            last = Some(match last {
                Some(cur) if cur > ended => cur,
                _ => ended.clone(),
            });
            let exit_tag = parsed.pointer("/exit/_tag").and_then(Value::as_str);
            let status_code = parsed
                .pointer("/status/code")
                .and_then(Value::as_str)
                .or_else(|| {
                    parsed
                        .pointer("/status/code")
                        .and_then(Value::as_i64)
                        .map(|_| "")
                });
            let status_code_num = parsed.pointer("/status/code").and_then(Value::as_i64);
            let is_failure = exit_tag == Some("Failure")
                || status_code_num == Some(2)
                || status_code == Some("2");
            let interrupted_attr =
                parsed.pointer("/attributes/effect.fiber.interrupted") == Some(&Value::Bool(true));
            let is_interrupted = exit_tag == Some("Interrupted")
                || interrupted_attr
                || (status_code_num == Some(1)
                    && parsed.pointer("/status/message").and_then(Value::as_str)
                        == Some("Interrupted"));
            if is_failure {
                failure_count += 1;
            }
            if is_interrupted {
                interruption_count += 1;
            }
            let entry = spans.entry(name.to_string()).or_insert((0, 0, 0.0, 0.0));
            entry.0 += 1;
            entry.2 += duration;
            entry.3 = entry.3.max(duration);
            if is_failure {
                entry.1 += 1;
            }
            if duration >= SLOW_SPAN_MS {
                slow_count += 1;
            }
            insert_bounded(
                &mut slowest,
                json!({
                    "name": name,
                    "durationMs": duration,
                    "endedAt": ended,
                    "traceId": trace_id,
                    "spanId": span_id,
                }),
                TOP_LIMIT,
                |a, b| {
                    b["durationMs"]
                        .as_f64()
                        .partial_cmp(&a["durationMs"].as_f64())
                        .unwrap_or(std::cmp::Ordering::Equal)
                },
            );
            if is_failure {
                let cause = parsed
                    .pointer("/exit/cause")
                    .and_then(Value::as_str)
                    .or_else(|| parsed.pointer("/status/message").and_then(Value::as_str))
                    .unwrap_or("Failure");
                insert_bounded(
                    &mut latest_failures,
                    json!({
                        "name": name,
                        "cause": cause,
                        "durationMs": duration,
                        "endedAt": ended,
                        "traceId": trace_id,
                        "spanId": span_id,
                    }),
                    RECENT_LIMIT,
                    |a, b| b["endedAt"].as_str().cmp(&a["endedAt"].as_str()),
                );
                let key = format!("{name}\0{cause}");
                let count = failures
                    .get(&key)
                    .and_then(|v| v["count"].as_u64())
                    .unwrap_or(0)
                    + 1;
                failures.insert(
                    key,
                    json!({
                        "name": name,
                        "cause": cause,
                        "count": count,
                        "lastSeenAt": ended,
                        "traceId": trace_id,
                        "spanId": span_id,
                    }),
                );
            }
            if let Some(events) = parsed.get("events").and_then(Value::as_array) {
                for event in events {
                    let Some(level) = event
                        .pointer("/attributes/effect.logLevel")
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let n = log_counts.get(level).and_then(Value::as_u64).unwrap_or(0) + 1;
                    log_counts.insert(level.to_string(), json!(n));
                    let lower = level.to_lowercase();
                    if !matches!(lower.as_str(), "warning" | "warn" | "error" | "fatal") {
                        continue;
                    }
                    let seen = event
                        .get("timeUnixNano")
                        .and_then(Value::as_str)
                        .and_then(nano_to_iso)
                        .unwrap_or_else(|| ended.clone());
                    insert_bounded(
                        &mut logs,
                        json!({
                            "spanName": name,
                            "level": level,
                            "message": event.get("name").and_then(Value::as_str).unwrap_or("Log event"),
                            "seenAt": seen,
                            "traceId": trace_id,
                            "spanId": span_id,
                        }),
                        RECENT_LIMIT,
                        |a, b| b["seenAt"].as_str().cmp(&a["seenAt"].as_str()),
                    );
                }
            }
        }
    }

    let mut top: Vec<Value> = spans
        .into_iter()
        .map(|(name, (count, fails, total, max))| {
            json!({
                "name": name,
                "count": count,
                "failureCount": fails,
                "totalDurationMs": total,
                "averageDurationMs": if count > 0 { total / count as f64 } else { 0.0 },
                "maxDurationMs": max,
            })
        })
        .collect();
    top.sort_by(|a, b| {
        b["count"].as_u64().cmp(&a["count"].as_u64()).then(
            b["maxDurationMs"]
                .as_f64()
                .partial_cmp(&a["maxDurationMs"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    top.truncate(TOP_LIMIT);
    let mut common: Vec<Value> = failures.into_values().collect();
    common.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    common.truncate(TOP_LIMIT);

    json!({
        "traceFilePath": trace.to_string_lossy(),
        "scannedFilePaths": scanned,
        "readAt": iso(now_ms()),
        "recordCount": record_count,
        "parseErrorCount": parse_errors,
        "firstSpanAt": first.map(|v| some(json!(v))).unwrap_or_else(none),
        "lastSpanAt": last.map(|v| some(json!(v))).unwrap_or_else(none),
        "failureCount": failure_count,
        "interruptionCount": interruption_count,
        "slowSpanThresholdMs": SLOW_SPAN_MS as u64,
        "slowSpanCount": slow_count,
        "logLevelCounts": log_counts,
        "topSpansByCount": top,
        "slowestSpans": slowest,
        "commonFailures": common,
        "latestFailures": latest_failures,
        "latestWarningAndErrorLogs": logs,
        "partialFailure": none(),
        "error": if found { none() } else { some(json!({
            "kind": "trace-file-not-found",
            "message": "No local trace files were found.",
        })) },
    })
}

fn insert_bounded(
    list: &mut Vec<Value>,
    item: Value,
    limit: usize,
    cmp: impl Fn(&Value, &Value) -> std::cmp::Ordering,
) {
    list.push(item);
    list.sort_by(cmp);
    list.truncate(limit);
}

fn check_otlp_endpoint(input: &Value, settings: &Value) -> Value {
    let signal = input
        .get("signal")
        .and_then(Value::as_str)
        .unwrap_or("traces");
    let url = input.get("url").and_then(Value::as_str).unwrap_or("");
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return json!({ "_tag": "Unreachable", "timedOut": false });
    }
    let saved_key = match signal {
        "metrics" => "otlpMetricsUrl",
        "logs" => "otlpLogsUrl",
        _ => "otlpTracesUrl",
    };
    let saved = settings
        .pointer(&format!("/observability/{saved_key}"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let target = if !saved.is_empty() && (url == saved || url == redact_url(saved)) {
        saved
    } else {
        url
    };
    let body = match signal {
        "metrics" => json!({ "resourceMetrics": [] }),
        "logs" => json!({ "resourceLogs": [] }),
        _ => json!({ "resourceSpans": [] }),
    };
    let started = Instant::now();
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(_) => return json!({ "_tag": "Unreachable", "timedOut": false }),
    };
    match client.post(target).json(&body).send() {
        Ok(response) => {
            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                json!({ "_tag": "Accepted", "latencyMs": started.elapsed().as_millis() as u64 })
            } else {
                json!({ "_tag": "Rejected", "status": status })
            }
        }
        Err(err) if err.is_timeout() => json!({ "_tag": "Unreachable", "timedOut": true }),
        Err(_) => json!({ "_tag": "Unreachable", "timedOut": false }),
    }
}

fn redact_url(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.to_string()
    } else {
        url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_resources_report_memory() {
        let last = Mutex::new(None);
        let snap = host_resources(Path::new("."), &last);
        assert!(snap["totalMemoryBytes"].as_u64().unwrap() > 0);
        assert!(snap["cpuCount"].as_u64().unwrap() > 0);
    }

    #[test]
    fn process_tree_includes_self() {
        let procs = collect_processes();
        assert!(procs
            .iter()
            .any(|p| p.pid == std::process::id() && p.category == "server"));
    }

    #[test]
    fn trace_diagnostics_reads_ndjson() {
        let dir = std::env::temp_dir().join(format!("rs3-trace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.trace.ndjson");
        std::fs::write(
            &path,
            r#"{"name":"rpc.probe","traceId":"t1","spanId":"s1","durationMs":12.5,"startTimeUnixNano":"1000000","endTimeUnixNano":"13500000","exit":{"_tag":"Success"}}
"#,
        )
        .unwrap();
        let result = read_trace_diagnostics(&path, 1);
        assert_eq!(result["recordCount"], 1);
        assert_eq!(result["topSpansByCount"][0]["name"], "rpc.probe");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
