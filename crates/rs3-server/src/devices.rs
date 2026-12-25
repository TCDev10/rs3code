//! Device hosts, simulators/emulators, device sessions, and the device hub proxy.

use crate::auth::iso;
use crate::auth::now_ms;
use crate::http;
use crate::rpc::{self, Out, ReqId};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

pub const DEVICE_HUB_ROUTE_PREFIX: &str = "/api/device-hub";
const LOCAL_HOST_ID: &str = "local";
const LOCAL_HOST_LABEL: &str = "This machine";
const HUB_VERSION: &str = "0.26.1";
const AGENT_VERSION: &str = "0.22.0";

pub struct Devices {
    inner: Mutex<Inner>,
    pub changes: broadcast::Sender<Value>,
    hub: Mutex<Option<HubProcess>>,
}

struct Inner {
    revision: i64,
    sessions: Vec<Value>,
    devices: Vec<Value>,
    host_status: String,
    host_status_detail: Option<String>,
    host_statuses: Value,
}

struct HubProcess {
    child: std::process::Child,
    origin: String,
    token: String,
}

impl Devices {
    pub fn new() -> Self {
        let (changes, _) = broadcast::channel(64);
        Self {
            inner: Mutex::new(Inner {
                revision: 0,
                sessions: Vec::new(),
                devices: Vec::new(),
                host_status: "disabled".into(),
                host_status_detail: None,
                host_statuses: json!({}),
            }),
            changes,
            hub: Mutex::new(None),
        }
    }

    pub fn snapshot(&self, state: &AppState) -> Value {
        let settings = state.settings.current();
        let enabled = settings
            .get("enableDeviceSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inner = self.inner.lock().unwrap();
        let hosts = host_summaries(state);
        let machine: Vec<Value> = hosts
            .iter()
            .filter(|h| {
                matches!(
                    h.get("kind").and_then(Value::as_str),
                    Some("local") | Some("ssh")
                )
            })
            .cloned()
            .collect();
        let eas: Vec<Value> = hosts
            .iter()
            .filter(|h| h.get("kind").and_then(Value::as_str) == Some("eas"))
            .cloned()
            .collect();
        let simlock: Vec<Value> = hosts
            .iter()
            .filter(|h| h.get("kind").and_then(Value::as_str) == Some("simlock"))
            .cloned()
            .collect();
        let host_status = if enabled {
            inner.host_status.clone()
        } else {
            "disabled".into()
        };
        let mut out = json!({
            "supportsHostRetry": true,
            "supportsToolUpdate": true,
            "supportsToolInspection": true,
            "supportsEasHosts": true,
            "supportsSimlockHosts": true,
            "hosts": machine,
            "hostStatus": host_status,
            "hostStatuses": if enabled { inner.host_statuses.clone() } else { json!({}) },
            "devices": if enabled { json!(inner.devices.clone()) } else { json!([]) },
            "sessions": if enabled { json!(inner.sessions.clone()) } else { json!([]) },
            "onboardingCompleted": settings.get("deviceOnboardingCompleted").and_then(Value::as_bool).unwrap_or(false),
            "agentAccessEnabled": settings.get("enableAgentDeviceAccess").and_then(Value::as_bool).unwrap_or(false),
            "hubBasePath": DEVICE_HUB_ROUTE_PREFIX,
            "revision": inner.revision,
        });
        if !eas.is_empty() {
            out["easHosts"] = json!(eas);
        }
        if settings
            .get("simlockDeviceHostsEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !simlock.is_empty()
        {
            out["simlockHosts"] = json!(simlock);
        }
        if let Some(detail) = &inner.host_status_detail {
            if enabled {
                out["hostStatusDetail"] = json!(detail);
            }
        }
        out
    }

    fn publish(&self, state: &AppState) -> Value {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.revision += 1;
        }
        let snap = self.snapshot(state);
        let _ = self.changes.send(snap.clone());
        snap
    }

    pub fn configure(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        let mut patch = json!({});
        if let Some(v) = input.get("enabled") {
            patch["enableDeviceSupport"] = v.clone();
        }
        if let Some(v) = input.get("agentAccessEnabled") {
            patch["enableAgentDeviceAccess"] = v.clone();
        }
        if let Some(v) = input.get("onboardingCompleted") {
            patch["deviceOnboardingCompleted"] = v.clone();
        }
        state.settings.apply_patch(&patch);
        let enabled = state
            .settings
            .current()
            .get("enableDeviceSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        {
            let mut inner = self.inner.lock().unwrap();
            if !enabled {
                inner.devices.clear();
                inner.sessions.clear();
                inner.host_status = "disabled".into();
                inner.host_status_detail = None;
                inner.host_statuses = json!({});
                drop(inner);
                self.stop_hub();
            } else {
                inner.host_status = "idle".into();
            }
        }
        if enabled {
            let _ = self.list(state, &json!({}));
        }
        Ok(self.publish(state))
    }

    pub fn list(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        let inspect_only = input.get("inspectOnly").and_then(Value::as_bool) == Some(true);
        if inspect_only {
            return Ok(self.snapshot(state));
        }
        if let Some(tool) = input.get("updateTool").and_then(Value::as_str) {
            self.update_tool(state, tool)?;
        }
        let enabled = state
            .settings
            .current()
            .get("enableDeviceSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled {
            return Ok(self.snapshot(state));
        }
        if !hub_entry(&state.t3_home).is_file() {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.host_status = "installing".into();
            }
            if let Err(err) = install_npm_tool(
                &state.t3_home,
                "expo-device-hub",
                HUB_VERSION,
                &["dist", "server", "cli.mjs"],
            ) {
                {
                    let mut inner = self.inner.lock().unwrap();
                    inner.host_status = "failed".into();
                    inner.host_status_detail = Some(err.clone());
                    inner.host_statuses = json!({
                        LOCAL_HOST_ID: { "status": "failed", "detail": err }
                    });
                }
                let listed = discover_local_devices();
                let (remote_devices, _) = discover_ssh_devices(state);
                let (eas_devices, _) = discover_eas_devices(state);
                let (simlock_devices, _) = discover_simlock_devices(state);
                {
                    let mut inner = self.inner.lock().unwrap();
                    inner.devices = listed.devices;
                    inner.devices.extend(remote_devices);
                    inner.devices.extend(eas_devices);
                    inner.devices.extend(simlock_devices);
                }
                return Ok(self.publish(state));
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            inner.host_status = "starting".into();
        }
        let listed = discover_local_devices();
        let mut devices = listed.devices;
        let (remote_devices, remote_statuses) = discover_ssh_devices(state);
        devices.extend(remote_devices);
        let (eas_devices, eas_statuses) = discover_eas_devices(state);
        devices.extend(eas_devices);
        let (simlock_devices, simlock_statuses) = discover_simlock_devices(state);
        devices.extend(simlock_devices);
        let _ = self.ensure_hub(state);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.devices = devices;
            inner.host_status = if listed.failed { "failed" } else { "ready" }.into();
            inner.host_status_detail = listed.detail.clone();
            let mut status = json!({
                "status": inner.host_status,
                "androidDiscoveryIncomplete": listed.android_incomplete,
            });
            if let Some(detail) = &listed.detail {
                status["detail"] = json!(detail);
            }
            let mut statuses = json!({ LOCAL_HOST_ID: status });
            if let Some(map) = statuses.as_object_mut() {
                for extra in [remote_statuses, eas_statuses, simlock_statuses] {
                    if let Some(obj) = extra.as_object() {
                        for (id, value) in obj {
                            map.insert(id.clone(), value.clone());
                        }
                    }
                }
            }
            inner.host_statuses = statuses;
        }
        Ok(self.publish(state))
    }

    pub fn retry_host(&self, state: &AppState, host_id: &str) -> Result<Value, String> {
        if host_id != LOCAL_HOST_ID {
            probe_remote_host(state, host_id)?;
        }
        self.list(state, &json!({}))
    }

    fn update_tool(&self, state: &AppState, tool: &str) -> Result<(), String> {
        let (name, version, entry) = match tool {
            "hub" => (
                "expo-device-hub",
                HUB_VERSION,
                &["dist", "server", "cli.mjs"][..],
            ),
            "agent" => (
                "agent-device",
                AGENT_VERSION,
                &["bin", "agent-device.mjs"][..],
            ),
            _ => return Err("unknown device tool".into()),
        };
        install_npm_tool(&state.t3_home, name, version, entry)
    }

    pub fn test_host(&self, input: &Value) -> Result<Value, String> {
        probe_ssh(input)
    }

    pub fn eas_account(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        let token = resolve_expo_token(state, input)?;
        expo_viewer(&token.0, &token.1)
    }

    pub fn simlock_identity(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        simlock_identity(state, input)
    }

    pub fn open(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        let enabled = state
            .settings
            .current()
            .get("enableDeviceSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled {
            return Err("Device support is disabled.".into());
        }
        let _ = self.list(state, &json!({}));
        let thread_id = input
            .get("threadId")
            .and_then(Value::as_str)
            .ok_or("threadId is required")?;
        let device_id = input
            .get("deviceId")
            .and_then(Value::as_str)
            .ok_or("deviceId is required")?;
        let platform = input
            .get("platform")
            .and_then(Value::as_str)
            .ok_or("platform is required")?;
        let host_id = input
            .get("hostId")
            .and_then(Value::as_str)
            .unwrap_or(LOCAL_HOST_ID);
        let boot = input.get("boot").and_then(Value::as_bool).unwrap_or(true);
        let devices = self.inner.lock().unwrap().devices.clone();
        let device = devices.iter().find(|d| {
            d.get("id").and_then(Value::as_str) == Some(device_id)
                && d.get("hostId").and_then(Value::as_str) == Some(host_id)
        });
        let Some(device) = device else {
            return Err(format!(
                "Device {device_id} was not found on host {host_id}."
            ));
        };
        let mut opened_id = device_id.to_string();
        if boot && device.get("booted").and_then(Value::as_bool) != Some(true) {
            opened_id = boot_device(platform, device_id)?;
        }
        let session = json!({
            "threadId": thread_id,
            "hostId": host_id,
            "deviceId": opened_id,
            "openedAs": device_id,
            "platform": platform,
            "openedAt": iso(now_ms()),
        });
        {
            let mut inner = self.inner.lock().unwrap();
            inner.sessions.retain(|s| {
                !(s.get("threadId").and_then(Value::as_str) == Some(thread_id)
                    && s.get("deviceId").and_then(Value::as_str) == Some(opened_id.as_str()))
            });
            inner.sessions.push(session.clone());
        }
        let _ = self.list(state, &json!({}));
        Ok(session)
    }

    pub fn close(&self, state: &AppState, input: &Value) -> Result<(), String> {
        let thread_id = input
            .get("threadId")
            .and_then(Value::as_str)
            .ok_or("threadId is required")?;
        let device_id = input.get("deviceId").and_then(Value::as_str);
        let shutdown = input.get("shutdown").and_then(Value::as_bool) == Some(true);
        let removed: Vec<Value> = {
            let mut inner = self.inner.lock().unwrap();
            let (keep, gone): (Vec<_>, Vec<_>) = inner.sessions.drain(..).partition(|s| {
                let same_thread = s.get("threadId").and_then(Value::as_str) == Some(thread_id);
                let same_device = device_id
                    .map(|id| s.get("deviceId").and_then(Value::as_str) == Some(id))
                    .unwrap_or(true);
                !(same_thread && same_device)
            });
            inner.sessions = keep;
            gone
        };
        if shutdown {
            for session in &removed {
                if let (Some(id), Some(platform)) = (
                    session.get("deviceId").and_then(Value::as_str),
                    session.get("platform").and_then(Value::as_str),
                ) {
                    let _ = shutdown_device(platform, id);
                }
            }
        }
        let _ = self.publish(state);
        Ok(())
    }

    pub fn shutdown(&self, state: &AppState, input: &Value) -> Result<(), String> {
        let device_id = input
            .get("deviceId")
            .and_then(Value::as_str)
            .ok_or("deviceId is required")?;
        let platform = input
            .get("platform")
            .and_then(Value::as_str)
            .ok_or("platform is required")?;
        shutdown_device(platform, device_id)?;
        let _ = self.list(state, &json!({}));
        Ok(())
    }

    pub fn detail(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        let device_id = input
            .get("deviceId")
            .and_then(Value::as_str)
            .ok_or("deviceId is required")?;
        let host_id = input
            .get("hostId")
            .and_then(Value::as_str)
            .unwrap_or(LOCAL_HOST_ID);
        let devices = {
            let inner = self.inner.lock().unwrap();
            if inner.devices.is_empty() {
                drop(inner);
                let _ = self.list(state, &json!({}));
                self.inner.lock().unwrap().devices.clone()
            } else {
                inner.devices.clone()
            }
        };
        let device = devices.iter().find(|d| {
            d.get("id").and_then(Value::as_str) == Some(device_id)
                && d.get("hostId").and_then(Value::as_str) == Some(host_id)
        });
        let Some(device) = device else {
            return Err(format!(
                "Device {device_id} was not found on host {host_id}."
            ));
        };
        let platform = device
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("android");
        read_detail(host_id, platform, device_id)
    }

    pub fn action(&self, state: &AppState, input: &Value) -> Result<Value, String> {
        run_action(input)?;
        self.detail(state, input)
    }

    fn ensure_hub(&self, state: &AppState) -> Result<(), String> {
        if let Some(hub) = self.hub.lock().unwrap().as_mut() {
            if hub.child.try_wait().ok().flatten().is_none() {
                return Ok(());
            }
        }
        let entry = hub_entry(&state.t3_home);
        if !entry.is_file() {
            return Err("Device hub is not installed.".into());
        }
        let node =
            which("node").ok_or_else(|| "Node is required to start the device hub.".to_string())?;
        let port = free_port()?;
        let origin = format!("http://127.0.0.1:{port}");
        let mut cmd = Command::new(node);
        if cfg!(windows) {
            cmd.arg("--import").arg(windows_hub_preload());
        }
        cmd.arg(&entry).args([
            "--port",
            &port.to_string(),
            "--host",
            "127.0.0.1",
            "--require-token",
            "--hide-sidebar",
            "--hide-boot-device",
        ]);
        if !cfg!(target_os = "macos") {
            cmd.args(["--platform", "android"]);
        }
        cmd.env("FORCE_COLOR", "0").env("NO_COLOR", "1");
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start device hub: {e}"))?;
        let token = read_hub_token(&mut child).unwrap_or_default();
        wait_http_ready(&origin, "/readyz", 30_000)?;
        *self.hub.lock().unwrap() = Some(HubProcess {
            child,
            origin,
            token,
        });
        Ok(())
    }

    fn stop_hub(&self) {
        if let Some(mut hub) = self.hub.lock().unwrap().take() {
            let _ = hub.child.kill();
            let _ = hub.child.wait();
        }
    }

    pub fn hub_origin(&self) -> Option<(String, String)> {
        self.hub
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| (h.origin.clone(), h.token.clone()))
    }
}

struct Listed {
    devices: Vec<Value>,
    detail: Option<String>,
    android_incomplete: bool,
    failed: bool,
}

fn host_summaries(state: &AppState) -> Vec<Value> {
    let settings = state.settings.current();
    let mut hosts = vec![local_summary(state)];
    if let Some(list) = settings.get("deviceHosts").and_then(Value::as_array) {
        for host in list {
            hosts.push(json!({
                "id": host.get("id").cloned().unwrap_or(json!("")),
                "kind": "ssh",
                "label": host.get("label").cloned().unwrap_or(json!("SSH host")),
                "platforms": [
                    { "platform": "ios", "available": false, "reason": "Not probed yet." },
                    { "platform": "android", "available": false, "reason": "Not probed yet." }
                ],
                "hubInstalled": false,
                "agentDeviceInstalled": false
            }));
        }
    }
    if let Some(list) = settings.get("easDeviceHosts").and_then(Value::as_array) {
        for host in list {
            hosts.push(json!({
                "id": host.get("id").cloned().unwrap_or(json!("")),
                "kind": "eas",
                "label": host.get("label").cloned().unwrap_or(json!("Expo")),
                "platforms": [
                    { "platform": "ios", "available": true },
                    { "platform": "android", "available": true }
                ],
                "hubInstalled": true,
                "agentDeviceInstalled": true
            }));
        }
    }
    if settings
        .get("simlockDeviceHostsEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if let Some(list) = settings.get("simlockDeviceHosts").and_then(Value::as_array) {
            for host in list {
                hosts.push(json!({
                    "id": host.get("id").cloned().unwrap_or(json!("")),
                    "kind": "simlock",
                    "label": host.get("label").cloned().unwrap_or(json!("Simlock")),
                    "platforms": [
                        { "platform": "ios", "available": true },
                        { "platform": "android", "available": true }
                    ],
                    "hubInstalled": true,
                    "agentDeviceInstalled": true
                }));
            }
        }
    }
    hosts
}

fn local_summary(state: &AppState) -> Value {
    let sdk = android_sdk();
    let ios_available = cfg!(target_os = "macos") && which("xcrun").is_some();
    let android_reason = android_unavailable_reason(&sdk);
    let ios = if ios_available {
        json!({ "platform": "ios", "available": true })
    } else {
        json!({ "platform": "ios", "available": false, "reason": "iOS Simulators need macOS with Xcode." })
    };
    let android = match &android_reason {
        Some(reason) => json!({ "platform": "android", "available": false, "reason": reason }),
        None => json!({ "platform": "android", "available": true }),
    };
    json!({
        "id": LOCAL_HOST_ID,
        "kind": "local",
        "label": LOCAL_HOST_LABEL,
        "platforms": [ios, android],
        "tools": {
            "hub": tool_version(&state.t3_home, "expo-device-hub", HUB_VERSION),
            "agent": tool_version(&state.t3_home, "agent-device", AGENT_VERSION)
        },
        "hubInstalled": hub_entry(&state.t3_home).is_file(),
        "agentDeviceInstalled": agent_entry(&state.t3_home).is_file()
    })
}

fn tool_version(base: &Path, name: &str, required: &str) -> Value {
    let dir = base.join("tools").join(name);
    let mut installed = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            if entry.path().join(".install-complete").is_file() {
                installed.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    json!({
        "requiredVersion": required,
        "installedVersions": installed,
        "runningVersion": Value::Null
    })
}

fn hub_entry(base: &Path) -> PathBuf {
    base.join("tools")
        .join("expo-device-hub")
        .join(HUB_VERSION)
        .join("node_modules")
        .join("expo-device-hub")
        .join("dist")
        .join("server")
        .join("cli.mjs")
}

fn agent_entry(base: &Path) -> PathBuf {
    base.join("tools")
        .join("agent-device")
        .join(AGENT_VERSION)
        .join("node_modules")
        .join("agent-device")
        .join("bin")
        .join("agent-device.mjs")
}

struct AndroidSdk {
    root: Option<PathBuf>,
    adb: Option<PathBuf>,
    emulator: Option<PathBuf>,
}

fn android_sdk() -> AndroidSdk {
    let mut candidates = Vec::new();
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                candidates.push(PathBuf::from(v));
            }
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        candidates.push(
            PathBuf::from(&home)
                .join("Library")
                .join("Android")
                .join("sdk"),
        );
        candidates.push(PathBuf::from(&home).join("Android").join("Sdk"));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join("Android").join("Sdk"));
        } else {
            candidates.push(
                PathBuf::from(home)
                    .join("AppData")
                    .join("Local")
                    .join("Android")
                    .join("Sdk"),
            );
        }
    }
    let adb_name = if cfg!(windows) { "adb.exe" } else { "adb" };
    let emu_name = if cfg!(windows) {
        "emulator.exe"
    } else {
        "emulator"
    };
    let mut adb_only = None;
    for root in candidates {
        let adb = root.join("platform-tools").join(adb_name);
        let emulator = root.join("emulator").join(emu_name);
        let has_adb = adb.is_file();
        let has_emu = emulator.is_file();
        if has_adb && has_emu {
            return AndroidSdk {
                root: Some(root),
                adb: Some(adb),
                emulator: Some(emulator),
            };
        }
        if has_adb && adb_only.is_none() {
            adb_only = Some(AndroidSdk {
                root: Some(root),
                adb: Some(adb),
                emulator: None,
            });
        }
    }
    adb_only.unwrap_or(AndroidSdk {
        root: None,
        adb: which(if cfg!(windows) { "adb.exe" } else { "adb" }).map(PathBuf::from),
        emulator: which(if cfg!(windows) {
            "emulator.exe"
        } else {
            "emulator"
        })
        .map(PathBuf::from),
    })
}

fn android_unavailable_reason(sdk: &AndroidSdk) -> Option<String> {
    if sdk.root.is_none() && sdk.adb.is_none() {
        return Some(
            "Android SDK was not found. Install it with Android Studio or set ANDROID_HOME to your SDK directory."
                .into(),
        );
    }
    if sdk.adb.is_none() {
        return Some(format!(
            "Android SDK Platform-Tools are missing from {}. Install them in Android Studio's SDK Manager.",
            sdk.root.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
        ));
    }
    None
}

fn discover_local_devices() -> Listed {
    let mut devices = Vec::new();
    let mut details = Vec::new();
    let mut android_incomplete = false;
    let sdk = android_sdk();
    if cfg!(target_os = "macos") {
        match run_cmd("xcrun", &["simctl", "list", "devices", "--json"], None) {
            Ok(out) if out.0 == 0 => devices.extend(parse_simctl(&out.1)),
            Ok(out) => details.push(format!("Could not list iOS simulators: {}", out.2.trim())),
            Err(e) => details.push(e),
        }
    }
    if let Some(adb) = sdk.adb.as_ref() {
        match run_cmd(
            adb.to_str().unwrap_or("adb"),
            &["devices", "-l"],
            sdk.root.as_deref(),
        ) {
            Ok(out) if out.0 == 0 => devices.extend(parse_adb_devices(&out.1)),
            Ok(_) | Err(_) => {
                android_incomplete = true;
                details.push("Could not list Android devices (adb devices -l).".into());
            }
        }
    }
    if let Some(emulator) = sdk.emulator.as_ref() {
        match run_cmd(
            emulator.to_str().unwrap_or("emulator"),
            &["-list-avds"],
            sdk.root.as_deref(),
        ) {
            Ok(out) if out.0 == 0 => {
                for name in out.1.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if !devices.iter().any(|d| {
                        d.get("platform").and_then(Value::as_str) == Some("android")
                            && d.get("name").and_then(Value::as_str) == Some(name)
                    }) {
                        devices.push(json!({
                            "hostId": LOCAL_HOST_ID,
                            "id": name,
                            "platform": "android",
                            "name": name,
                            "version": "Android",
                            "booted": false,
                            "physical": false
                        }));
                    }
                }
            }
            Ok(out) => {
                android_incomplete = true;
                details.push(format!(
                    "Could not list Android virtual devices (emulator -list-avds, exit code {}). Discovered devices remain available.",
                    out.0
                ));
            }
            Err(e) => {
                android_incomplete = true;
                details.push(e);
            }
        }
    }
    Listed {
        failed: false,
        detail: if details.is_empty() {
            None
        } else {
            Some(details.join("\n"))
        },
        android_incomplete,
        devices,
    }
}

pub fn parse_adb_devices(stdout: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in stdout.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else { continue };
        let state = parts.next().unwrap_or("");
        if state != "device" && state != "offline" && state != "unauthorized" {
            continue;
        }
        let mut model = serial.to_string();
        for part in parts {
            if let Some(v) = part.strip_prefix("model:") {
                model = v.replace('_', " ");
            }
        }
        let physical = !serial.starts_with("emulator-");
        out.push(json!({
            "hostId": LOCAL_HOST_ID,
            "id": serial,
            "platform": "android",
            "name": model,
            "version": "Android",
            "booted": state == "device",
            "physical": physical
        }));
    }
    out
}

fn parse_simctl(stdout: &str) -> Vec<Value> {
    let Ok(v) = serde_json::from_str::<Value>(stdout) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(devices) = v.get("devices").and_then(Value::as_object) else {
        return out;
    };
    for (runtime, list) in devices {
        let Some(list) = list.as_array() else {
            continue;
        };
        for device in list {
            if device.get("isAvailable").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let id = device.get("udid").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            out.push(json!({
                "hostId": LOCAL_HOST_ID,
                "id": id,
                "platform": "ios",
                "name": device.get("name").and_then(Value::as_str).unwrap_or(id),
                "version": runtime,
                "booted": device.get("state").and_then(Value::as_str) == Some("Booted"),
                "physical": false
            }));
        }
    }
    out
}

fn boot_device(platform: &str, device_id: &str) -> Result<String, String> {
    if platform == "ios" {
        let out = run_cmd("xcrun", &["simctl", "boot", device_id], None)?;
        if out.0 != 0 && !out.2.contains("already booted") {
            return Err(format!(
                "Device {device_id} failed to boot: The simulator or emulator could not start."
            ));
        }
        let _ = run_cmd("xcrun", &["simctl", "bootstatus", device_id, "-b"], None);
        return Ok(device_id.to_string());
    }
    if device_id.starts_with("emulator-") {
        return Ok(device_id.to_string());
    }
    let sdk = android_sdk();
    let emulator = sdk
        .emulator
        .ok_or_else(|| "Android emulator is not available.".to_string())?;
    Command::new(&emulator)
        .args(["-avd", device_id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Device {device_id} failed to boot: {e}"))?;
    let adb = sdk.adb.ok_or_else(|| "adb is not available.".to_string())?;
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Ok(out) = run_cmd(
            adb.to_str().unwrap_or("adb"),
            &["devices"],
            sdk.root.as_deref(),
        ) {
            for device in parse_adb_devices(&out.1) {
                if device.get("booted").and_then(Value::as_bool) == Some(true)
                    && device.get("physical").and_then(Value::as_bool) == Some(false)
                {
                    return Ok(device
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or(device_id)
                        .to_string());
                }
            }
        }
    }
    Err(format!(
        "Device {device_id} failed to boot: The device did not become ready in time."
    ))
}

fn shutdown_device(platform: &str, device_id: &str) -> Result<(), String> {
    if platform == "ios" {
        let out = run_cmd("xcrun", &["simctl", "shutdown", device_id], None)?;
        if out.0 != 0 {
            return Err(out.2);
        }
        return Ok(());
    }
    let sdk = android_sdk();
    let adb = sdk.adb.ok_or_else(|| "adb is not available.".to_string())?;
    let serial = if device_id.starts_with("emulator-") {
        device_id.to_string()
    } else {
        device_id.to_string()
    };
    let out = run_cmd(
        adb.to_str().unwrap_or("adb"),
        &["-s", &serial, "emu", "kill"],
        sdk.root.as_deref(),
    )?;
    if out.0 != 0 {
        let _ = run_cmd(
            adb.to_str().unwrap_or("adb"),
            &["-s", &serial, "shell", "reboot", "-p"],
            sdk.root.as_deref(),
        );
    }
    Ok(())
}

fn read_detail(host_id: &str, platform: &str, device_id: &str) -> Result<Value, String> {
    let settings = if platform == "ios" {
        json!({})
    } else {
        android_settings(device_id)
    };
    Ok(json!({
        "hostId": host_id,
        "deviceId": device_id,
        "settings": settings,
        "foregroundApp": android_foreground(platform, device_id),
        "readAt": iso(now_ms()),
    }))
}

fn android_settings(serial: &str) -> Value {
    let night = adb_shell(serial, &["cmd", "uimode", "night"]).unwrap_or_default();
    let font = adb_shell(serial, &["settings", "get", "system", "font_scale"]).unwrap_or_default();
    let scale: f64 = font.trim().parse().unwrap_or(1.0);
    let text_size = if scale <= 0.9 {
        "small"
    } else if scale >= 1.25 {
        "extra-large"
    } else if scale >= 1.1 {
        "large"
    } else {
        "default"
    };
    json!({
        "appearance": if night.to_lowercase().contains("yes") { "dark" } else { "light" },
        "textSize": text_size,
    })
}

fn android_foreground(platform: &str, device_id: &str) -> Value {
    if platform != "android" {
        return Value::Null;
    }
    let out = adb_shell(device_id, &["dumpsys", "activity", "activities"]).unwrap_or_default();
    for line in out.lines() {
        if let Some(rest) = line.split("mResumedActivity").nth(1) {
            if let Some(pkg) = rest.split_whitespace().find(|p| p.contains('/')) {
                let id = pkg
                    .split('/')
                    .next()
                    .unwrap_or(pkg)
                    .trim_matches(|c| c == '{' || c == '}');
                return json!({ "id": id });
            }
        }
    }
    Value::Null
}

fn run_action(input: &Value) -> Result<(), String> {
    let device_id = input
        .get("deviceId")
        .and_then(Value::as_str)
        .ok_or("deviceId is required")?;
    let kind = input.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "setAppearance" => {
            let dark = input.get("value").and_then(Value::as_str) == Some("dark");
            adb_shell(
                device_id,
                &["cmd", "uimode", "night", if dark { "yes" } else { "no" }],
            )?;
        }
        "setTextSize" => {
            let value = match input
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("default")
            {
                "small" => "0.85",
                "large" => "1.15",
                "extra-large" => "1.3",
                _ => "1.0",
            };
            adb_shell(
                device_id,
                &["settings", "put", "system", "font_scale", value],
            )?;
        }
        "setToggle" => {
            let setting = input.get("setting").and_then(Value::as_str).unwrap_or("");
            let on = input.get("value").and_then(Value::as_bool).unwrap_or(false);
            match setting {
                "networkEnabled" => {
                    let state = if on { "enable" } else { "disable" };
                    adb_shell(device_id, &["svc", "wifi", state])?;
                    adb_shell(device_id, &["svc", "data", state])?;
                }
                "reduceMotion" => {
                    let scale = if on { "0" } else { "1" };
                    for key in [
                        "animator_duration_scale",
                        "transition_animation_scale",
                        "window_animation_scale",
                    ] {
                        adb_shell(device_id, &["settings", "put", "global", key, scale])?;
                    }
                }
                _ => return Err(format!("Device {kind} is not supported on android.")),
            }
        }
        "setOrientation" => {
            let value = input
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("portrait");
            let rotation = match value {
                "landscape_left" => "1",
                "portrait_upside_down" => "2",
                "landscape_right" => "3",
                _ => "0",
            };
            adb_shell(
                device_id,
                &["cmd", "window", "user-rotation", "lock", rotation],
            )?;
        }
        "setLocation" => {
            let lat = input.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
            let lon = input
                .get("longitude")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            adb_emu(
                device_id,
                &["geo", "fix", &lon.to_string(), &lat.to_string()],
            )?;
        }
        "clearLocation" => {}
        "openUrl" => {
            let url = input.get("url").and_then(Value::as_str).unwrap_or("");
            adb_shell(
                device_id,
                &["am", "start", "-a", "android.intent.action.VIEW", "-d", url],
            )?;
        }
        "launchApp" => {
            let app = input.get("appId").and_then(Value::as_str).unwrap_or("");
            adb_shell(
                device_id,
                &[
                    "monkey",
                    "-p",
                    app,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
            )?;
        }
        "terminateApp" => {
            let app = input.get("appId").and_then(Value::as_str).unwrap_or("");
            adb_shell(device_id, &["am", "force-stop", app])?;
        }
        "setPermission" => {
            let app = input.get("appId").and_then(Value::as_str).unwrap_or("");
            let perm = input
                .get("permission")
                .and_then(Value::as_str)
                .unwrap_or("");
            let decision = input
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("grant");
            let verb = if decision == "grant" {
                "grant"
            } else {
                "revoke"
            };
            if let Some(android) = android_permission(perm) {
                adb_shell(device_id, &["pm", verb, app, android])?;
            }
        }
        other => return Err(format!("Device {other} is not supported on android.")),
    }
    Ok(())
}

fn android_permission(permission: &str) -> Option<&'static str> {
    Some(match permission {
        "camera" => "android.permission.CAMERA",
        "microphone" => "android.permission.RECORD_AUDIO",
        "photos" => "android.permission.READ_MEDIA_IMAGES",
        "contacts" => "android.permission.READ_CONTACTS",
        "calendar" => "android.permission.READ_CALENDAR",
        "location" => "android.permission.ACCESS_FINE_LOCATION",
        "notifications" => "android.permission.POST_NOTIFICATIONS",
        "motion" => "android.permission.ACTIVITY_RECOGNITION",
        _ => return None,
    })
}

fn adb_shell(serial: &str, args: &[&str]) -> Result<String, String> {
    let sdk = android_sdk();
    let adb = sdk.adb.ok_or_else(|| "adb is not available.".to_string())?;
    let mut all = vec!["-s", serial, "shell"];
    all.extend_from_slice(args);
    let out = run_cmd(adb.to_str().unwrap_or("adb"), &all, sdk.root.as_deref())?;
    if out.0 != 0 {
        return Err(out.2);
    }
    Ok(out.1)
}

fn adb_emu(serial: &str, args: &[&str]) -> Result<String, String> {
    let sdk = android_sdk();
    let adb = sdk.adb.ok_or_else(|| "adb is not available.".to_string())?;
    let mut all = vec!["-s", serial, "emu"];
    all.extend_from_slice(args);
    let out = run_cmd(adb.to_str().unwrap_or("adb"), &all, sdk.root.as_deref())?;
    if out.0 != 0 {
        return Err(out.2);
    }
    Ok(out.1)
}

fn run_cmd(
    bin: &str,
    args: &[&str],
    sdk_root: Option<&Path>,
) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(root) = sdk_root {
        cmd.env("ANDROID_HOME", root);
        let path = std::env::var("PATH").unwrap_or_default();
        let extra = root.join("platform-tools");
        let sep = if cfg!(windows) { ";" } else { ":" };
        cmd.env("PATH", format!("{}{sep}{path}", extra.display()));
    }
    let output = cmd.output().map_err(|e| format!("cannot run {bin}: {e}"))?;
    Ok((
        output.status.code().unwrap_or(1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn install_npm_tool(base: &Path, name: &str, version: &str, entry: &[&str]) -> Result<(), String> {
    let dir = base.join("tools").join(name).join(version);
    let mut entry_path = dir.join("node_modules").join(name);
    for part in entry {
        entry_path = entry_path.join(part);
    }
    if entry_path.is_file() && dir.join(".install-complete").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let npm = which("npm").ok_or_else(|| {
        "Device support needs npm, which is not on the T3 server's PATH. Install npm (it comes with Node.js from nodejs.org), restart T3 Code, then retry.".to_string()
    })?;
    let output = Command::new(npm)
        .args([
            "install",
            "--prefix",
            dir.to_str().unwrap_or("."),
            "--no-fund",
            "--no-audit",
            &format!("{name}@{version}"),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Installing {name} failed (exit code {}).",
            output.status.code().unwrap_or(1)
        ));
    }
    std::fs::write(dir.join(".install-complete"), version).map_err(|e| e.to_string())?;
    Ok(())
}

fn probe_ssh(input: &Value) -> Result<Value, String> {
    let target = input
        .get("target")
        .and_then(Value::as_str)
        .ok_or("target is required")?;
    let mut args = vec!["-o", "BatchMode=yes", "-o", "ConnectTimeout=8"];
    let port;
    if let Some(p) = input.get("port").and_then(Value::as_u64) {
        port = p.to_string();
        args.extend(["-p", &port]);
    }
    let identity;
    if let Some(file) = input.get("identityFile").and_then(Value::as_str) {
        identity = file.to_string();
        args.extend(["-i", &identity]);
    }
    args.push(target);
    args.extend(["node", "-e", "console.log(JSON.stringify({ok:true}))"]);
    let output = Command::new("ssh")
        .args(&args)
        .output()
        .map_err(|e| format!("Could not connect to this host over SSH: {e}"))?;
    if !output.status.success() {
        return Err("Could not connect to this host over SSH.".into());
    }
    Ok(json!({
        "id": input.get("id").cloned().unwrap_or(json!("ssh")),
        "kind": "ssh",
        "label": input.get("label").cloned().unwrap_or(json!(target)),
        "platforms": [
            { "platform": "ios", "available": false, "reason": "iOS needs macOS with Xcode and working xcrun simctl." },
            { "platform": "android", "available": true }
        ],
        "hubInstalled": false,
        "agentDeviceInstalled": false
    }))
}

fn simlock_catalog_id(platform: &str, model: &str, os_version: Option<&str>) -> String {
    match os_version.filter(|v| !v.is_empty()) {
        Some(v) => format!("simlock:{platform}@{}:{model}", urlencoding_simple(v)),
        None => format!("simlock:{platform}:{model}"),
    }
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn simlock_platform_version(platform: &str, raw: Option<&str>) -> String {
    let prefix = if platform == "ios" { "iOS" } else { "Android" };
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => format!("{prefix} {v}"),
        None => prefix.to_owned(),
    }
}

fn parse_simlock_catalog(host_id: &str, catalog: &Value) -> Vec<Value> {
    let mut devices = Vec::new();
    let Some(platforms) = catalog.get("platforms").and_then(Value::as_array) else {
        return devices;
    };
    for entry in platforms {
        let Some(platform) = entry.get("platform").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(platform, "ios" | "android")
            || entry.get("virtualDevices").and_then(Value::as_bool) == Some(false)
        {
            continue;
        }
        let Some(model_runtimes) = entry.get("modelRuntimes").and_then(Value::as_object) else {
            continue;
        };
        let model_classes = entry.get("modelClasses").and_then(Value::as_object);
        let model_workers = entry.get("modelWorkers").and_then(Value::as_object);
        for (model, runtimes_val) in model_runtimes {
            let Some(runtimes) = runtimes_val.as_array() else {
                continue;
            };
            if runtimes.is_empty() {
                continue;
            }
            if let Some(workers) = model_workers
                .and_then(|m| m.get(model))
                .and_then(Value::as_array)
            {
                if workers.is_empty() {
                    continue;
                }
            }
            if let Some(kind) = model_classes
                .and_then(|m| m.get(model))
                .and_then(Value::as_str)
            {
                if kind != "phone" && kind != "tablet" {
                    continue;
                }
            }
            let latest = runtimes.last().and_then(Value::as_str);
            devices.push(json!({
                "id": simlock_catalog_id(platform, model, None),
                "platform": platform,
                "name": model,
                "version": simlock_platform_version(platform, latest),
                "booted": false,
                "physical": false,
                "hostId": host_id,
            }));
        }
    }
    devices
}

fn parse_simlock_phones(host_id: &str, status: &Value) -> Vec<Value> {
    let usable_workers: std::collections::HashSet<&str> = status
        .get("workers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|w| {
            w.get("connection").and_then(Value::as_str) == Some("connected")
                && w.get("drained").and_then(Value::as_bool) != Some(true)
        })
        .filter_map(|w| w.get("id").and_then(Value::as_str))
        .collect();
    let mut by_id = std::collections::BTreeMap::<String, Value>::new();
    for device in status
        .get("devices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if device.get("physical").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let spec = &device["spec"];
        let Some(platform) = spec.get("platform").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(platform, "ios" | "android") {
            continue;
        }
        if let Some(class) = device.get("class").and_then(Value::as_str) {
            if class != "phone" && class != "tablet" {
                continue;
            }
        }
        let state = device.get("state").and_then(Value::as_str).unwrap_or("");
        if !matches!(state, "ready" | "available" | "idle" | "online") {
            continue;
        }
        if let Some(worker_id) = device.get("workerId").and_then(Value::as_str) {
            if !usable_workers.contains(worker_id) {
                continue;
            }
        }
        let Some(model) = spec.get("model").and_then(Value::as_str) else {
            continue;
        };
        let os_version = spec.get("osVersion").and_then(Value::as_str);
        let id = simlock_catalog_id(platform, model, os_version);
        by_id.insert(
            id.clone(),
            json!({
                "id": id,
                "platform": platform,
                "name": model,
                "version": simlock_platform_version(platform, os_version),
                "booted": false,
                "physical": true,
                "hostId": host_id,
            }),
        );
    }
    by_id.into_values().collect()
}

fn discover_eas_devices(state: &AppState) -> (Vec<Value>, Value) {
    let mut devices = Vec::new();
    let mut statuses = json!({});
    let settings = state.settings.current();
    let Some(list) = settings.get("easDeviceHosts").and_then(Value::as_array) else {
        return (devices, statuses);
    };
    for host in list {
        let Some(id) = host.get("id").and_then(Value::as_str) else {
            continue;
        };
        if host.get("enabled").and_then(Value::as_bool) == Some(false) {
            statuses[id] = json!({ "status": "disabled" });
            continue;
        }
        let has_token = secret_string(host.get("accessToken")).is_some()
            || std::env::var("EXPO_TOKEN").is_ok_and(|t| !t.trim().is_empty())
            || eas_login_token().is_some();
        if !has_token {
            statuses[id] = json!({
                "status": "failed",
                "detail": "Sign in to Expo to use cloud simulators.",
            });
            continue;
        }
        devices.push(json!({
            "id": "eas-ios",
            "platform": "ios",
            "name": "iPhone (Expo Simulator)",
            "version": "Cloud",
            "booted": false,
            "physical": false,
            "hostId": id,
        }));
        devices.push(json!({
            "id": "eas-android",
            "platform": "android",
            "name": "Android (Expo Simulator)",
            "version": "Cloud",
            "booted": false,
            "physical": false,
            "hostId": id,
        }));
        statuses[id] = json!({ "status": "ready" });
    }
    (devices, statuses)
}

fn discover_simlock_devices(state: &AppState) -> (Vec<Value>, Value) {
    let mut devices = Vec::new();
    let mut statuses = json!({});
    let settings = state.settings.current();
    if !settings
        .get("simlockDeviceHostsEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return (devices, statuses);
    }
    let Some(list) = settings.get("simlockDeviceHosts").and_then(Value::as_array) else {
        return (devices, statuses);
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return (devices, statuses),
    };
    for host in list {
        let Some(id) = host.get("id").and_then(Value::as_str) else {
            continue;
        };
        if host.get("enabled").and_then(Value::as_bool) == Some(false) {
            statuses[id] = json!({ "status": "disabled" });
            continue;
        }
        let gateway = host
            .get("gatewayUrl")
            .and_then(Value::as_str)
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("AGENT_DEVICE_GATEWAY_URL").ok());
        let Some(gateway) = gateway else {
            statuses[id] = json!({
                "status": "failed",
                "detail": "This Simlock host has no gateway URL.",
            });
            continue;
        };
        let token = secret_string(host.get("agentToken"))
            .or_else(|| {
                std::env::var("AGENT_DEVICE_DAEMON_AUTH_TOKEN")
                    .ok()
                    .filter(|t| !t.is_empty())
            });
        let Some(token) = token else {
            statuses[id] = json!({
                "status": "failed",
                "detail": "No agent token for this Simlock gateway.",
            });
            continue;
        };
        let catalog_res = client
            .get(format!("{gateway}/v1/catalog"))
            .header("authorization", format!("Bearer {token}"))
            .send();
        let catalog = match catalog_res {
            Ok(resp) if resp.status().is_success() => match resp.json::<Value>() {
                Ok(v) => v,
                Err(e) => {
                    statuses[id] = json!({ "status": "failed", "detail": e.to_string() });
                    continue;
                }
            },
            Ok(resp) => {
                statuses[id] = json!({
                    "status": "failed",
                    "detail": format!("Simlock gateway returned HTTP {}.", resp.status().as_u16()),
                });
                continue;
            }
            Err(_) => {
                statuses[id] = json!({
                    "status": "failed",
                    "detail": format!("Could not reach the Simlock gateway at {gateway}."),
                });
                continue;
            }
        };
        let mut found = parse_simlock_catalog(id, &catalog);
        if let Ok(resp) = client
            .get(format!("{gateway}/v1/status"))
            .header("authorization", format!("Bearer {token}"))
            .send()
        {
            if resp.status().is_success() {
                if let Ok(status_json) = resp.json::<Value>() {
                    found.extend(parse_simlock_phones(id, &status_json));
                }
            }
        }
        devices.extend(found);
        statuses[id] = json!({ "status": "ready" });
    }
    (devices, statuses)
}

fn discover_ssh_devices(state: &AppState) -> (Vec<Value>, Value) {
    let mut devices = Vec::new();
    let mut statuses = json!({});
    let settings = state.settings.current();
    let Some(list) = settings.get("deviceHosts").and_then(Value::as_array) else {
        return (devices, statuses);
    };
    for host in list {
        let Some(id) = host.get("id").and_then(Value::as_str) else {
            continue;
        };
        match ssh_adb_devices(host) {
            Ok(mut found) => {
                for device in &mut found {
                    device["hostId"] = json!(id);
                }
                devices.extend(found);
                statuses[id] = json!({ "status": "ready" });
            }
            Err(detail) => {
                statuses[id] = json!({ "status": "failed", "detail": detail });
            }
        }
    }
    (devices, statuses)
}

fn ssh_adb_devices(host: &Value) -> Result<Vec<Value>, String> {
    let target = host
        .get("target")
        .and_then(Value::as_str)
        .ok_or("SSH host is missing a target.")?;
    let mut args = vec!["-o", "BatchMode=yes", "-o", "ConnectTimeout=8"];
    let port;
    if let Some(p) = host.get("port").and_then(Value::as_u64) {
        port = p.to_string();
        args.extend(["-p", &port]);
    }
    let identity;
    if let Some(file) = host.get("identityFile").and_then(Value::as_str) {
        identity = file.to_string();
        args.extend(["-i", &identity]);
    }
    args.push(target);
    args.extend(["adb", "devices", "-l"]);
    let output = Command::new("ssh")
        .args(&args)
        .output()
        .map_err(|e| format!("Could not connect to this host over SSH: {e}"))?;
    if !output.status.success() {
        return Err("Could not list Android devices on this SSH host.".into());
    }
    Ok(parse_adb_devices(&String::from_utf8_lossy(&output.stdout)))
}

fn probe_remote_host(state: &AppState, host_id: &str) -> Result<(), String> {
    let settings = state.settings.current();
    if let Some(list) = settings.get("deviceHosts").and_then(Value::as_array) {
        if let Some(host) = list
            .iter()
            .find(|h| h.get("id").and_then(Value::as_str) == Some(host_id))
        {
            probe_ssh(host)?;
            return Ok(());
        }
    }
    Err(format!("Unknown host {host_id}."))
}

fn resolve_expo_token(state: &AppState, input: &Value) -> Result<(String, String), String> {
    if let Some(token) = secret_string(input.get("accessToken")) {
        return Ok((token, "settings".into()));
    }
    if let Some(host_id) = input.get("hostId").and_then(Value::as_str) {
        let settings = state.settings.current();
        if let Some(list) = settings.get("easDeviceHosts").and_then(Value::as_array) {
            if let Some(host) = list
                .iter()
                .find(|h| h.get("id").and_then(Value::as_str) == Some(host_id))
            {
                if let Some(token) = secret_string(host.get("accessToken")) {
                    return Ok((token, "settings".into()));
                }
            }
        }
    }
    if let Ok(token) = std::env::var("EXPO_TOKEN") {
        if !token.trim().is_empty() {
            return Ok((token, "env".into()));
        }
    }
    if let Some(token) = eas_login_token() {
        return Ok((token, "eas-login".into()));
    }
    Err("Sign in to Expo to check this account.".into())
}

fn secret_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(map)) => map
            .get("value")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn eas_login_token() -> Option<String> {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()?;
    let path = PathBuf::from(home).join(".expo").join("state.json");
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.pointer("/auth/sessionSecret")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn expo_viewer(token: &str, source: &str) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let body = json!({
        "query": "query { me { username, accounts { id, name } } }"
    });
    let response = client
        .post("https://api.expo.dev/graphql")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .map_err(|_| "Could not complete the Expo account check.".to_string())?;
    if response.status() == 401 || response.status() == 403 {
        return Err(format!(
            "Expo rejected the credential (HTTP {}).",
            response.status().as_u16()
        ));
    }
    if !response.status().is_success() {
        return Err("Could not complete the Expo account check.".into());
    }
    let payload: Value = response
        .json()
        .map_err(|_| "Expo refused the account check.".to_string())?;
    let username = payload
        .pointer("/data/me/username")
        .and_then(Value::as_str)
        .unwrap_or("");
    if username.is_empty() {
        return Err("Expo refused the account check.".into());
    }
    let apps = payload
        .pointer("/data/me/accounts")
        .and_then(Value::as_array)
        .map(|accounts| {
            accounts
                .iter()
                .filter_map(|a| {
                    Some(json!({
                        "id": a.get("id")?.as_str()?,
                        "fullName": a.get("name").and_then(Value::as_str).unwrap_or(""),
                    }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(json!({
        "signedInAs": username,
        "credentialSource": source,
        "apps": apps
    }))
}

fn simlock_identity(state: &AppState, input: &Value) -> Result<Value, String> {
    let gateway = input
        .get("gatewayUrl")
        .and_then(Value::as_str)
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("AGENT_DEVICE_GATEWAY_URL").ok())
        .ok_or_else(|| {
            "This machine's agent-device does not point at a Simlock gateway.".to_string()
        })?;
    let (token, source) = if let Some(token) = secret_string(input.get("agentToken")) {
        (token, "entered")
    } else if let Some(host_id) = input.get("hostId").and_then(Value::as_str) {
        let settings = state.settings.current();
        let saved = settings
            .get("simlockDeviceHosts")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter()
                    .find(|h| h.get("id").and_then(Value::as_str) == Some(host_id))
            })
            .and_then(|h| secret_string(h.get("agentToken")));
        match saved {
            Some(token) => (token, "settings"),
            None => {
                let env = std::env::var("AGENT_DEVICE_DAEMON_AUTH_TOKEN").unwrap_or_default();
                if env.is_empty() {
                    return Err("No agent token for this gateway on this machine.".into());
                }
                (env, "env")
            }
        }
    } else {
        let env = std::env::var("AGENT_DEVICE_DAEMON_AUTH_TOKEN").unwrap_or_default();
        if env.is_empty() {
            return Err("No agent token for this gateway on this machine.".into());
        }
        (env, "env")
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(format!("{gateway}/v1/identity"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .map_err(|_| format!("Could not reach the Simlock gateway at {gateway}."))?;
    if !response.status().is_success() {
        return Err("The Simlock gateway rejected this token.".into());
    }
    let payload: Value = response.json().unwrap_or(json!({}));
    let role = payload
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("agent");
    if role != "agent" {
        return Err(format!(
            "That is a {role} token. Create one with --role agent."
        ));
    }
    Ok(json!({
        "gatewayUrl": gateway,
        "signedInAs": payload.get("name").and_then(Value::as_str).unwrap_or("agent"),
        "tokenSource": source
    }))
}

fn free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(listener.local_addr().map_err(|e| e.to_string())?.port())
}

fn windows_hub_preload() -> String {
    "data:text/javascript,export {}".into()
}

fn read_hub_token(child: &mut std::process::Child) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let stdout = child.stdout.take()?;
    let reader = BufReader::new(stdout);
    for line in reader.lines().flatten().take(80) {
        if let Some(idx) = line.find("token=") {
            let token = line[idx + 6..]
                .split(|c: char| {
                    !c.is_ascii_alphanumeric() && c != '.' && c != '~' && c != '-' && c != '_'
                })
                .next()
                .unwrap_or("");
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

fn wait_http_ready(origin: &str, path: &str, timeout_ms: u64) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let url = format!("{origin}{path}");
    while std::time::Instant::now() < deadline {
        if client
            .get(&url)
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err("Device hub did not become ready.".into())
}

pub fn handle_rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
) -> bool {
    match method {
        "device.configure" => {
            send(tx, &id, state.devices.configure(state, &payload));
            true
        }
        "device.list" => {
            if payload.get("retryHostId").and_then(Value::as_str).is_some() {
                let host = payload
                    .get("retryHostId")
                    .and_then(Value::as_str)
                    .unwrap_or("local");
                send(tx, &id, state.devices.retry_host(state, host));
            } else {
                send(tx, &id, state.devices.list(state, &payload));
            }
            true
        }
        "device.testHost" => {
            send(tx, &id, state.devices.test_host(&payload));
            true
        }
        "device.easAccount" => {
            send(tx, &id, state.devices.eas_account(state, &payload));
            true
        }
        "device.simlockIdentity" => {
            send(tx, &id, state.devices.simlock_identity(state, &payload));
            true
        }
        "device.open" => {
            send(tx, &id, state.devices.open(state, &payload));
            true
        }
        "device.close" => {
            match state.devices.close(state, &payload) {
                Ok(()) => {
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(e) => {
                    let _ = tx.send(rpc::defect(&id, e));
                }
            }
            true
        }
        "device.shutdown" => {
            match state.devices.shutdown(state, &payload) {
                Ok(()) => {
                    let _ = tx.send(rpc::success(&id, Value::Null));
                }
                Err(e) => {
                    let _ = tx.send(rpc::defect(&id, e));
                }
            }
            true
        }
        "device.detail" => {
            send(tx, &id, state.devices.detail(state, &payload));
            true
        }
        "device.action" => {
            send(tx, &id, state.devices.action(state, &payload));
            true
        }
        "subscribeDeviceState" => {
            let initial = state.devices.snapshot(state);
            let _ = tx.send(rpc::chunk(&id, vec![initial]));
            let enabled = state
                .settings
                .current()
                .get("enableDeviceSupport")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if enabled {
                let state2 = state.clone();
                std::thread::spawn(move || {
                    let _ = state2.devices.list(&state2, &json!({}));
                });
            }
            let mut changes = state.devices.changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            let handle = tokio::spawn(async move {
                loop {
                    match changes.recv().await {
                        Ok(item) => {
                            if tx2.send(rpc::chunk(&id2, vec![item])).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            streams.insert(id, handle);
            true
        }
        _ => false,
    }
}

fn send(tx: &mpsc::UnboundedSender<Out>, id: &ReqId, result: Result<Value, String>) {
    match result {
        Ok(v) => {
            let _ = tx.send(rpc::success(id, v));
        }
        Err(e) => {
            let _ = tx.send(rpc::defect(id, e));
        }
    }
}

fn hub_path_allowed(path: &str, upgrade: bool, method: &Method) -> Result<(), StatusCode> {
    let allowed_get = hub_get_path(path);
    let allowed_mut = hub_mut_path(path);
    let allowed_ws = path == "/api/devices/ws"
        || path == "/vendor/serve-sim/helper/ws"
        || path == "/vendor/serve-emu/ws";
    if upgrade {
        return if allowed_ws {
            Ok(())
        } else {
            Err(StatusCode::NOT_FOUND)
        };
    }
    if method == Method::GET || method == Method::HEAD {
        if allowed_get {
            Ok(())
        } else {
            Err(StatusCode::NOT_FOUND)
        }
    } else if allowed_mut {
        Ok(())
    } else if allowed_get {
        Err(StatusCode::METHOD_NOT_ALLOWED)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

fn hub_get_path(path: &str) -> bool {
    matches!(
        path,
        "/api/devices"
            | "/vendor/serve-sim/api"
            | "/vendor/serve-sim/api/screenshot"
            | "/vendor/serve-sim/api/event-log"
            | "/vendor/serve-sim/api/event-log/events"
            | "/vendor/serve-sim/appstate"
            | "/vendor/serve-emu/api"
            | "/vendor/serve-emu/api/devices"
            | "/vendor/serve-emu/api/screenshot"
            | "/vendor/serve-emu/api/stream-mode"
            | "/vendor/serve-emu/api/stream-settings"
            | "/vendor/serve-emu/api/accessibility"
            | "/vendor/serve-emu/api/fold"
            | "/vendor/serve-emu/health"
    ) || helper_get_path(path)
}

fn hub_mut_path(path: &str) -> bool {
    matches!(
        path,
        "/vendor/serve-sim/api/screenshot"
            | "/vendor/serve-emu/webrtc/offer"
            | "/vendor/serve-emu/webrtc/close"
            | "/vendor/serve-emu/api/screenshot"
            | "/vendor/serve-emu/api/stream-mode"
            | "/vendor/serve-emu/api/stream-settings"
            | "/vendor/serve-emu/api/fold"
    ) || helper_mut_path(path)
}

fn helper_segments(path: &str) -> Option<Vec<&str>> {
    path.strip_prefix("/vendor/serve-sim/helper/")
        .map(|rest| rest.split('/').collect())
}

fn helper_get_path(path: &str) -> bool {
    let Some(parts) = helper_segments(path) else {
        return false;
    };
    match parts.as_slice() {
        [id, leaf] if !id.is_empty() => matches!(
            *leaf,
            "stream.mjpeg" | "stream.avcc" | "config" | "health" | "ax" | "foreground"
        ),
        [id, "panel", panel, "stream.avcc"]
            if !id.is_empty() && (*panel == "1" || *panel == "3") =>
        {
            true
        }
        [id, "webrtc", action] if !id.is_empty() => *action == "offer" || *action == "close",
        _ => false,
    }
}

fn helper_mut_path(path: &str) -> bool {
    let Some(parts) = helper_segments(path) else {
        return false;
    };
    matches!(parts.as_slice(), [id, "webrtc", action] if !id.is_empty() && (*action == "offer" || *action == "close"))
}

pub async fn hub(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    req: axum::extract::Request,
) -> Response {
    let path = uri.path();
    let hub_path = path.strip_prefix(DEVICE_HUB_ROUTE_PREFIX).unwrap_or("/");
    let hub_path = if hub_path.is_empty() { "/" } else { hub_path };
    let upgrade = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if let Err(status) = hub_path_allowed(hub_path, upgrade, &method) {
        return status.into_response();
    }
    let ticket_ok = query
        .get("wsTicket")
        .map(|t| state.auth.check_ticket(t))
        .unwrap_or(false);
    if !ticket_ok && http::authenticate(&state, &headers).is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = state.devices.ensure_hub(&state);
    let Some((origin, token)) = state.devices.hub_origin() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Device hub is not running").into_response();
    };
    if !upgrade
        && (hub_path == "/vendor/serve-sim/api/screenshot"
            || hub_path == "/vendor/serve-emu/api/screenshot")
    {
        if let Some(device) = query.get("device") {
            if let Ok(png) = screenshot_png(device) {
                return (
                    StatusCode::OK,
                    [
                        ("content-type", "image/png"),
                        ("cache-control", "no-store, no-transform"),
                    ],
                    png,
                )
                    .into_response();
            }
        }
    }
    let mut search: Vec<(String, String)> = query
        .iter()
        .filter(|(k, _)| *k != "wsTicket" && *k != "hostId")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    search.sort();
    let qs = if search.is_empty() {
        String::new()
    } else {
        format!(
            "?{}",
            search
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&")
        )
    };
    let upstream = format!("{origin}{hub_path}{qs}");
    if upgrade {
        let (mut parts, body) = req.into_parts();
        let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(ws) => ws,
            Err(rej) => return rej.into_response(),
        };
        let _ = body;
        return ws
            .on_upgrade(move |socket| proxy_ws(socket, upstream.replace("http", "ws"), token));
    }
    proxy_http(method, upstream, token, req).await
}

fn screenshot_png(device: &str) -> Result<Vec<u8>, String> {
    let sdk = android_sdk();
    let adb = sdk.adb.ok_or("adb missing")?;
    let output = Command::new(adb)
        .args(["-s", device, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() || output.stdout.len() < 8 {
        return Err("screenshot failed".into());
    }
    Ok(output.stdout)
}

async fn proxy_http(
    method: Method,
    url: String,
    token: String,
    req: axum::extract::Request,
) -> Response {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let mut builder = client.request(method, url);
    if !token.is_empty() {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    if !body.is_empty() {
        builder = builder.body(body);
    }
    match builder.send().await {
        Ok(response) => {
            let status =
                StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let bytes = response.bytes().await.unwrap_or_default();
            let mut res = Response::new(Body::from(bytes));
            *res.status_mut() = status;
            if let Ok(v) = axum::http::HeaderValue::from_str(&content_type) {
                res.headers_mut()
                    .insert(axum::http::header::CONTENT_TYPE, v);
            }
            res.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store, no-transform"),
            );
            res
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn proxy_ws(socket: WebSocket, url: String, token: String) {
    let request = match tokio_tungstenite_connect(&url, &token).await {
        Ok(s) => s,
        Err(_) => return,
    };
    let (mut client_sink, mut client_stream) = socket.split();
    let (mut up_sink, mut up_stream) = request.split();
    let client_to_up = async {
        while let Some(Ok(msg)) = client_stream.next().await {
            let mapped = match msg {
                Message::Text(t) => {
                    tokio_tungstenite::tungstenite::Message::Text(t.to_string().into())
                }
                Message::Binary(b) => tokio_tungstenite::tungstenite::Message::Binary(b),
                Message::Close(_) => break,
                _ => continue,
            };
            if up_sink.send(mapped).await.is_err() {
                break;
            }
        }
    };
    let up_to_client = async {
        while let Some(Ok(msg)) = up_stream.next().await {
            let mapped = match msg {
                tokio_tungstenite::tungstenite::Message::Text(t) => {
                    Message::Text(t.to_string().into())
                }
                tokio_tungstenite::tungstenite::Message::Binary(b) => Message::Binary(b),
                tokio_tungstenite::tungstenite::Message::Close(_) => break,
                _ => continue,
            };
            if client_sink.send(mapped).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = client_to_up => {}
        _ = up_to_client => {}
    }
}

async fn tokio_tungstenite_connect(
    url: &str,
    token: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    if !token.is_empty() {
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(s, _)| s)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_output() {
        let text = "List of devices attached\nemulator-5554          device product:sdk model:Pixel_7 device:emu64a\nZX1G22          device usb:1-1 product:panther model:Pixel_7 device:panther\n";
        let devices = parse_adb_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["id"], "emulator-5554");
        assert_eq!(devices[0]["physical"], false);
        assert_eq!(devices[1]["name"], "Pixel 7");
        assert_eq!(devices[1]["physical"], true);
    }

    #[test]
    fn hub_allows_known_paths_only() {
        assert!(hub_path_allowed("/api/devices", false, &Method::GET).is_ok());
        assert!(hub_path_allowed("/secret", false, &Method::GET).is_err());
        assert!(hub_path_allowed("/api/devices/ws", true, &Method::GET).is_ok());
        assert!(hub_path_allowed(
            "/vendor/serve-sim/helper/udid-1/stream.mjpeg",
            false,
            &Method::GET
        )
        .is_ok());
        assert!(hub_path_allowed("/vendor/serve-emu/api/fold", false, &Method::POST).is_ok());
        assert_eq!(
            hub_path_allowed("/api/devices", false, &Method::POST).unwrap_err(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[test]
    fn parses_simlock_catalog_and_enrolled_phones() {
        let catalog = json!({
            "platforms": [
                {
                    "platform": "ios",
                    "modelRuntimes": {
                        "iPhone 17 Pro": ["26.0", "27.0"],
                        "Apple TV": ["26.0"]
                    },
                    "modelClasses": {
                        "iPhone 17 Pro": "phone",
                        "Apple TV": "tv"
                    },
                    "modelWorkers": {
                        "iPhone 17 Pro": ["w1"]
                    }
                },
                {
                    "platform": "android",
                    "virtualDevices": false,
                    "modelRuntimes": { "Pixel 9": ["36"] }
                }
            ]
        });
        let virtual_devices = parse_simlock_catalog("sim-1", &catalog);
        assert_eq!(virtual_devices.len(), 1);
        assert_eq!(virtual_devices[0]["id"], "simlock:ios:iPhone 17 Pro");
        assert_eq!(virtual_devices[0]["version"], "iOS 27.0");
        assert_eq!(virtual_devices[0]["physical"], false);
        assert_eq!(virtual_devices[0]["hostId"], "sim-1");

        let status = json!({
            "workers": [
                { "id": "w1", "connection": "connected", "drained": false },
                { "id": "w2", "connection": "connected", "drained": true }
            ],
            "devices": [
                {
                    "physical": true,
                    "class": "phone",
                    "state": "ready",
                    "workerId": "w1",
                    "spec": { "platform": "android", "model": "Pixel 9", "osVersion": "15" }
                },
                {
                    "physical": true,
                    "class": "phone",
                    "state": "ready",
                    "workerId": "w2",
                    "spec": { "platform": "android", "model": "Pixel 8", "osVersion": "14" }
                }
            ]
        });
        let phones = parse_simlock_phones("sim-1", &status);
        assert_eq!(phones.len(), 1);
        assert_eq!(phones[0]["id"], "simlock:android@15:Pixel 9");
        assert_eq!(phones[0]["physical"], true);
        assert_eq!(phones[0]["version"], "Android 15");
    }
}
