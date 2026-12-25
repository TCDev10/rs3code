//! `server.updateProvider`, as the reference's `ProviderMaintenanceRunner`
//! runs it: the instance's update command (from [`maintenance`]) runs in the
//! background, one per instance and one per installation (`lockKey`) at a
//! time, also across servers on this machine. Its progress is the
//! instance's `updateState` (`queued`, `running`, then `succeeded`,
//! `unchanged` or `failed`), which every provider row the server shows
//! carries and config subscribers receive with `providerStatuses`. After
//! the command the driver's instances are checked again, and the new
//! version decides between `succeeded` and `unchanged`.
use super::maintenance::{self, Capabilities, Update};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `proper-lockfile`'s `stale` and `update` as the reference sets them.
const MACHINE_LOCK_STALE: Duration = Duration::from_secs(60);
const MACHINE_LOCK_REFRESH: Duration = Duration::from_secs(10);
const MACHINE_LOCK_RETRY: Duration = Duration::from_secs(1);

const UNVERIFIED: &str =
    "Could not verify the latest provider version. Check the network connection and try again.";
const UNSUPPORTED: &str = "This provider does not support one-click updates.";
const ALREADY_RUNNING: &str = "An update is already running for this provider.";
const OPENCODE_SERVER_RESTART_MESSAGE: &str =
    "OpenCode CLI updated. Restart the configured local OpenCode server to use the new version.";

/// The update states of one server's provider instances, and the locks that
/// keep their updates apart.
#[derive(Default)]
pub(crate) struct Updates {
    /// Each instance's `updateState`, with the version it was asked for.
    states: Mutex<HashMap<String, (Value, Option<String>)>>,
    /// Instances with an update queued or running (`targetKey`).
    running: Mutex<HashMap<String, String>>,
    /// One lock per installation (`lockKey`).
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    advisories: Mutex<HashMap<String, Value>>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::RwLock<()>>>>,
}

impl Updates {
    pub(crate) fn gate(&self, driver: &str) -> Arc<tokio::sync::RwLock<()>> {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(driver.to_owned())
            .or_default()
            .clone()
    }

    pub(crate) fn record_advisory(&self, instance_id: &str, row: &Value) {
        self.settle_with(instance_id, row);
        if let Some(advisory) = row.get("versionAdvisory") {
            self.advisories
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(instance_id.to_owned(), advisory.clone());
        }
    }

    /// `applyProviderUpdateState`: `row` with the instance's update state,
    /// or without one.
    pub(crate) fn apply(&self, instance_id: &str, mut row: Value) -> Value {
        let state = self
            .states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id)
            .map(|(state, _)| state.clone());
        let advisory = self
            .advisories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id)
            .cloned();
        if let Some(object) = row.as_object_mut() {
            if let Some(advisory) = advisory {
                object.insert("versionAdvisory".into(), advisory);
            }
            match state {
                Some(state) => {
                    object.insert("updateState".into(), state);
                }
                None => {
                    object.remove("updateState");
                }
            }
        }
        row
    }

    /// `syncProvider`: a check that finds the latest version clears a failed
    /// or unchanged update, unless it asked for a specific version.
    pub(crate) fn settle_with(&self, instance_id: &str, row: &Value) {
        if row["versionAdvisory"]["status"] != "current" {
            return;
        }
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let clears = states.get(instance_id).is_some_and(|(state, target)| {
            target.is_none() && matches!(state["status"].as_str(), Some("unchanged" | "failed"))
        });
        if clears {
            states.remove(instance_id);
        }
    }

    fn set(&self, instance_id: &str, state: Value, target_version: Option<&str>) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        if state["status"] == "idle" {
            states.remove(instance_id);
        } else {
            states.insert(
                instance_id.to_owned(),
                (state, target_version.map(str::to_owned)),
            );
        }
    }

    fn acquire_target(&self, instance_id: &str, driver: &str, update: &Update) -> bool {
        let target = installation_target(driver, update);
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains_key(instance_id) || running.values().any(|key| *key == target) {
            return false;
        }
        running.insert(instance_id.to_owned(), target);
        true
    }

    fn release_target(&self, instance_id: &str) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance_id);
    }

    fn lock_for(&self, lock_key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(lock_key.to_owned())
            .or_default()
            .clone()
    }
}

fn installation_target(driver: &str, update: &Update) -> String {
    std::iter::once(driver)
        .chain([update.lock_key.as_str(), update.executable.as_str()])
        .chain(update.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\0")
}

/// What the runner needs from the provider registry.
pub(super) trait Host: Send + Sync + 'static {
    fn updates(&self) -> &Updates;
    fn installation_gate(&self, driver: &str) -> Arc<tokio::sync::RwLock<()>>;
    fn update_managed(
        &self,
        _version: Option<&str>,
        _progress: impl Fn(&str) + Send + Sync,
    ) -> impl Future<Output = Result<(), String>> + Send {
        std::future::ready(Err(UNSUPPORTED.into()))
    }

    fn manifest(&self) -> Arc<Value> {
        super::installation::manifest()
    }
    fn recipients(
        &self,
        instance_id: &str,
        _driver: &str,
        _target: &str,
    ) -> impl Future<Output = Vec<String>> + Send {
        std::future::ready(vec![instance_id.to_owned()])
    }

    /// Tell config subscribers the provider rows changed.
    fn changed(&self);
    /// The instance's maintenance capabilities as its CLI is installed now;
    /// `None` for an unknown instance or one of another driver.
    fn capabilities(
        &self,
        instance_id: &str,
        driver: &str,
    ) -> impl Future<Output = Option<Capabilities>> + Send;
    /// Every provider row, with its update state.
    fn providers(&self) -> impl Future<Output = Value> + Send;
    /// Check the instance again (`refreshInstance`); its row after.
    fn refresh(&self, instance_id: &str) -> impl Future<Output = Option<Value>> + Send;
    /// `refreshAfterUpdate`: check the driver's enabled instances and the
    /// updated one, after their latest-version answers are dropped; the
    /// updated instance's row, if it was checked.
    fn refresh_after_update(
        &self,
        driver: &str,
        instance_id: &str,
    ) -> impl Future<Output = Option<Value>> + Send;
}

fn update_error(provider: &str, reason: &str) -> Value {
    json!({"_tag": "ServerProviderUpdateError", "provider": provider, "reason": reason})
}

fn update_state(
    status: &str,
    started_at: Option<&str>,
    finished_at: Option<&str>,
    message: Option<&str>,
    output: Option<String>,
) -> Value {
    json!({
        "status": status,
        "startedAt": started_at,
        "finishedAt": finished_at,
        "message": message,
        "output": output,
    })
}

/// `server.updateProvider`: `{providers}` once the update finished (whether
/// or not it worked), or a `ServerProviderUpdateError` when it cannot start.
pub(crate) async fn update_provider(state: &Arc<AppState>, params: &Value) -> Result<Value, Value> {
    run(Arc::new(AppHost(state.clone())), params).await
}

pub(super) async fn run<H: Host>(host: Arc<H>, params: &Value) -> Result<Value, Value> {
    let provider = params["provider"].as_str().unwrap_or_default().to_owned();
    let instance_id = params["instanceId"]
        .as_str()
        .unwrap_or(&provider)
        .to_owned();
    let target_version = params["targetVersion"].as_str().map(str::to_owned);
    let Some(update) = host
        .capabilities(&instance_id, &provider)
        .await
        .and_then(|caps| caps.update)
    else {
        return Err(update_error(&provider, UNSUPPORTED));
    };
    if !host
        .updates()
        .acquire_target(&instance_id, &provider, &update)
    {
        return Err(update_error(&provider, ALREADY_RUNNING));
    }
    let target = installation_target(&provider, &update);
    let job = Run {
        host: host.clone(),
        provider,
        instance_id: instance_id.clone(),
        target_version,
        recipients: Mutex::new(vec![instance_id.clone()]),
        started_at: Mutex::new(None),
        settled: std::sync::atomic::AtomicBool::new(false),
    };
    // An installer cannot be killed mid-install safely, so the update
    // outlives a caller that disconnects.
    let task = tokio::spawn(async move {
        job.update_recipients(&target).await;
        job.locked(update).await
    });
    match task.await {
        Ok(providers) => Ok(providers),
        Err(_) => Ok(json!({"providers": host.providers().await})),
    }
}

/// One update of one instance.
struct Run<H: Host> {
    host: Arc<H>,
    provider: String,
    instance_id: String,
    target_version: Option<String>,
    recipients: Mutex<Vec<String>>,
    started_at: Mutex<Option<String>>,
    settled: std::sync::atomic::AtomicBool,
}

impl<H: Host> Drop for Run<H> {
    fn drop(&mut self) {
        // An update stopped before it finished (the server shutting down)
        // must not stay "running".
        if !self.settled.load(std::sync::atomic::Ordering::SeqCst) {
            let started_at = self
                .started_at
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.set(update_state(
                "failed",
                started_at.as_deref(),
                Some(&super::now_iso()),
                Some("Update stopped before it finished."),
                None,
            ));
        }
        self.host.updates().release_target(&self.instance_id);
    }
}

impl<H: Host> Run<H> {
    async fn update_recipients(&self, target: &str) {
        let next = self
            .host
            .recipients(&self.instance_id, &self.provider, target)
            .await;
        let mut recipients = self.recipients.lock().unwrap_or_else(|e| e.into_inner());
        for id in recipients.iter().filter(|id| !next.contains(id)) {
            self.host.updates().set(id, json!({"status":"idle"}), None);
        }
        *recipients = next;
    }

    fn set(&self, state: Value) {
        for id in self
            .recipients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            self.host
                .updates()
                .set(id, state.clone(), self.target_version.as_deref());
        }
        self.host.changed();
    }

    fn running(&self, started_at: &str, message: &str) {
        self.set(update_state(
            "running",
            Some(started_at),
            None,
            Some(message),
            None,
        ));
    }

    async fn finish(&self, state: Value) -> Value {
        self.settled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set(state);
        json!({"providers": self.host.providers().await})
    }

    /// `withCommandLock`: queued until no other update of the installation
    /// runs, here or in another server on this machine.
    async fn locked(&self, update: Update) -> Value {
        self.set(update_state(
            "queued",
            None,
            None,
            Some("Waiting for another provider update to finish."),
            None,
        ));
        let lock = self.host.updates().lock_for(&update.lock_key);
        let _local = lock.lock().await;
        let Some(_machine) = MachineLock::acquire(&update.lock_key).await else {
            return self
                .finish(update_state(
                    "failed",
                    None,
                    Some(&super::now_iso()),
                    Some("Could not lock the provider installation. Refresh and try again."),
                    None,
                ))
                .await;
        };
        self.update(&update).await
    }

    async fn update(&self, update: &Update) -> Value {
        let started_at = super::now_iso();
        *self.started_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(started_at.clone());
        let failed = |message: &str, output: Option<String>| {
            update_state(
                "failed",
                Some(&started_at),
                Some(&super::now_iso()),
                Some(message),
                output,
            )
        };
        self.running(&started_at, "Checking for the latest version");

        // The executable may have changed while the update waited.
        let fresh = self
            .host
            .capabilities(&self.instance_id, &self.provider)
            .await
            .filter(|caps| {
                caps.update
                    .as_ref()
                    .is_some_and(|fresh| fresh.lock_key == update.lock_key)
            });
        let Some(fresh) = fresh else {
            return self
                .finish(failed(
                    "Provider installation changed. Refresh and try again.",
                    None,
                ))
                .await;
        };

        let fresh_update = fresh.update.as_ref().expect("checked update capability");
        let target = installation_target(&self.provider, fresh_update);
        if target != installation_target(&self.provider, update) {
            self.update_recipients(&target).await;
            self.running(&started_at, "Checking for the latest version");
        }

        // Compatibility is judged on what an unpinned command installs now.
        let candidate = match &self.target_version {
            Some(version) => Some(version.clone()),
            None => {
                maintenance::invalidate_latest(&fresh);
                maintenance::resolve_latest(&fresh).await
            }
        };
        if fresh.require_verified_latest && self.target_version.is_none() && candidate.is_none() {
            return self.finish(failed(UNVERIFIED, None)).await;
        }
        let advisory = super::installation::resolve_compatibility(
            &self.host.manifest()["compatibility"],
            &self.provider,
            candidate.as_deref(),
        );
        let status = advisory.as_ref().map(|a| a["status"].clone());
        let command = match &self.target_version {
            Some(version) => maintenance::targeted_update(&fresh, version),
            None => maintenance::latest_update_action(&fresh, candidate.as_deref()),
        };
        let rejected = match &self.target_version {
            Some(version) => {
                command.is_none()
                    || advisory
                        .as_ref()
                        .is_none_or(|a| a["recommendedVersion"] != version.as_str())
                    || status.as_ref().is_none_or(|s| s != "supported")
            }
            None => status
                .as_ref()
                .is_some_and(|s| s == "broken" || s == "unsupported"),
        };
        let Some(command) = command.filter(|_| !rejected) else {
            return self
                .finish(failed(
                    if self.target_version.is_some() {
                        "This version is no longer recommended or this installer cannot install a specific version. Refresh provider settings."
                    } else {
                        "The latest provider version is incompatible with this T3 Code release. Review provider settings."
                    },
                    None,
                ))
                .await;
        };

        if self.target_version.is_none() {
            let prior = self.instance_row().await;
            let checked = self.host.refresh(&self.instance_id).await;
            let verified = match checked {
                Some(row) => {
                    Some(super::installation::with_version_advisory(row, Some(&fresh), true).await)
                }
                None => None,
            };
            let already_current = prior
                .zip(verified.as_ref())
                .is_some_and(|(prior, verified)| {
                    verified["checkedAt"] != prior["checkedAt"]
                        && verified["installed"] == true
                        && verified["status"] != "error"
                        && verified["versionAdvisory"]["status"] == "current"
                });
            if already_current {
                let verified = verified.unwrap_or_default();
                return self
                    .finish(update_state(
                        "succeeded",
                        Some(&started_at),
                        Some(&super::now_iso()),
                        Some(if needs_opencode_server_restart(&verified) {
                            OPENCODE_SERVER_RESTART_MESSAGE
                        } else {
                            "Already up to date."
                        }),
                        None,
                    ))
                    .await;
            }
        }

        let result = if command.lock_key == super::antigravity_install::MANAGED_LOCK {
            self.running(&started_at, "Installing the latest version");
            self.host
                .update_managed(candidate.as_deref(), |message| {
                    self.running(&started_at, message)
                })
                .await
                .map(|()| Some(0))
        } else {
            self.running(&started_at, "Waiting for running provider work to finish.");
            let gate = self.host.installation_gate(&self.provider);
            let exclusive = gate.write().await;
            let current = self
                .host
                .capabilities(&self.instance_id, &self.provider)
                .await;
            if current
                .as_ref()
                .and_then(|caps| caps.update.as_ref())
                .is_none_or(|current| installation_target(&self.provider, current) != target)
            {
                return self
                    .finish(failed(
                        "Provider installation changed. Refresh and try again.",
                        None,
                    ))
                    .await;
            }
            if fresh.require_verified_latest && self.target_version.is_none() {
                self.running(&started_at, "Checking for the latest version");
                maintenance::invalidate_latest(&fresh);
                let Some(latest) = maintenance::resolve_latest(&fresh).await else {
                    return self.finish(failed(UNVERIFIED, None)).await;
                };
                let compatibility = super::installation::resolve_compatibility(
                    &self.host.manifest()["compatibility"],
                    &self.provider,
                    Some(&latest),
                );
                if compatibility.as_ref().is_some_and(|advisory| {
                    matches!(advisory["status"].as_str(), Some("broken" | "unsupported"))
                }) {
                    return self.finish(failed("The latest provider version is incompatible with this T3 Code release. Review provider settings.", None)).await;
                }
            }
            self.running(&started_at, &format!("Running {}", describe(&command)));
            let result = run_command(&command).await;
            drop(exclusive);
            result
        };
        let finished_at = super::now_iso();
        let result = match result {
            Ok(result) => result,
            Err(message) => return self.finish(failed(&message, None)).await,
        };
        if result != Some(0) {
            return self
                .finish(update_state(
                    "failed",
                    Some(&started_at),
                    Some(&finished_at),
                    Some(&format!(
                        "Update command exited with code {}.",
                        result.unwrap_or(-1)
                    )),
                    None,
                ))
                .await;
        }

        self.running(&started_at, "Verifying the installed version");
        let verified_caps = self
            .host
            .capabilities(&self.instance_id, &self.provider)
            .await
            .unwrap_or_else(|| maintenance::manual(None, None));
        maintenance::invalidate_latest(&verified_caps);
        let verified = match self
            .host
            .refresh_after_update(&self.provider, &self.instance_id)
            .await
        {
            Some(row) => Some(
                super::installation::with_version_advisory(row, Some(&verified_caps), true).await,
            ),
            None => None,
        };
        if let Some(row) = &verified {
            self.host.updates().record_advisory(&self.instance_id, row);
        }
        // A probe can fail transiently; a missing version alone is no failure.
        let could_not_verify = verified.as_ref().is_none_or(|row| {
            let installed_version = match row.get("installedVersion") {
                Some(installed) => installed.as_str(),
                None => row["version"].as_str(),
            };
            row["installed"] != true
                || (row["status"] == "error"
                    && (row["auth"]["status"] != "unauthenticated" || row["version"].is_null()))
                || self.target_version.as_ref().is_some_and(|target| {
                    installed_version.map(|v| v.strip_prefix('v').unwrap_or(v))
                        != Some(target.as_str())
                })
        });
        let still_outdated = self.target_version.is_none()
            && verified
                .as_ref()
                .is_some_and(|row| row["versionAdvisory"]["status"] == "behind_latest");
        let message = if could_not_verify {
            "Update command completed, but T3 Code could not verify the provider version."
        } else if still_outdated {
            "Update command completed, but T3 Code still detects an outdated provider version."
        } else if verified.as_ref().is_some_and(needs_opencode_server_restart) {
            OPENCODE_SERVER_RESTART_MESSAGE
        } else {
            "Provider updated."
        };
        self.finish(update_state(
            if could_not_verify || still_outdated {
                "unchanged"
            } else {
                "succeeded"
            },
            Some(&started_at),
            Some(&finished_at),
            Some(message),
            None,
        ))
        .await
    }

    async fn instance_row(&self) -> Option<Value> {
        self.host
            .providers()
            .await
            .as_array()?
            .iter()
            .find(|row| row["instanceId"] == self.instance_id.as_str())
            .cloned()
    }
}

fn needs_opencode_server_restart(row: &Value) -> bool {
    row["driver"] == "opencode"
        && row["installedVersion"].is_string()
        && row["version"].is_string()
        && row["installedVersion"] != row["version"]
}

// ---------------------------------------------------------------------------
// The command

async fn run_command(update: &Update) -> Result<Option<i32>, String> {
    let resolved = update
        .env
        .as_ref()
        .and_then(|env| maintenance::resolve_command_path(&update.executable, env));
    let mut command =
        super::process::command_for(resolved.as_deref().unwrap_or(&update.executable));
    command
        .args(&update.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(env) = &update.env {
        command.envs(env);
    }
    if update.lock_key.starts_with("antigravity-path:") {
        command.env_remove("AGY_CLI_DISABLE_AUTO_UPDATE");
    }
    command
        .status()
        .await
        .map(|status| status.code())
        .map_err(|_| "Failed to run the update command.".into())
}

/// `describeCommand`: the executable's name and the arguments.
fn describe(update: &Update) -> String {
    let executable = update
        .executable
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(&update.executable);
    std::iter::once(executable)
        .chain(update.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The reference's `proper-lockfile` lease on
/// `<tmp>/t3code-provider-updates/<sha256(lockKey)[..32]>`: a `.lock`
/// directory whose mtime is refreshed while it is held. Refuse installation
/// when exclusivity cannot be established.
struct MachineLock {
    path: PathBuf,
    refresh: tokio::task::JoinHandle<()>,
}

impl MachineLock {
    fn path(lock_key: &str) -> PathBuf {
        use sha2::Digest;
        let digest = hex::encode(sha2::Sha256::digest(lock_key.as_bytes()));
        std::env::temp_dir()
            .join("t3code-provider-updates")
            .join(format!("{}.lock", &digest[..32]))
    }

    async fn acquire(lock_key: &str) -> Option<Self> {
        let path = Self::path(lock_key);
        if let Some(parent) = path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if builder.recursive(true).create(parent).is_err() {
                return None;
            }
            let meta = parent.symlink_metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // Never follow another user's lock paths in a shared temp directory.
                if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
                    return None;
                }
            }
        }
        loop {
            match std::fs::create_dir(&path) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = match path.symlink_metadata() {
                        Ok(meta) if meta.is_dir() => meta,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        _ => return None,
                    };
                    if meta.modified().ok()?.elapsed().ok()? > MACHINE_LOCK_STALE {
                        // Another owner may have replaced a stale directory since stat.
                        // Never unlink a lock we did not create.
                        return None;
                    }
                    tokio::time::sleep(MACHINE_LOCK_RETRY).await;
                }
                Err(_) => return None,
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x02000000).access_mode(0x100); // BACKUP_SEMANTICS, WRITE_ATTRIBUTES
        }
        let Ok(directory) = options.open(&path) else {
            let _ = std::fs::remove_dir(&path);
            return None;
        };
        let refresh = tokio::spawn(async move {
            let mut interval = tokio::time::interval(MACHINE_LOCK_REFRESH);
            interval.tick().await;
            loop {
                interval.tick().await;
                let _ = directory.set_modified(std::time::SystemTime::now());
            }
        });
        Some(Self { path, refresh })
    }
}

impl Drop for MachineLock {
    fn drop(&mut self) {
        self.refresh.abort();
        let _ = std::fs::remove_dir(&self.path);
    }
}

// ---------------------------------------------------------------------------
// The server's registry

struct AppHost(Arc<AppState>);

impl AppHost {
    fn row(&self, instance_id: &str) -> Option<Value> {
        self.0.server_config()["providers"]
            .as_array()?
            .iter()
            .find(|row| row["instanceId"] == instance_id)
            .cloned()
    }
}

impl Host for AppHost {
    async fn update_managed(
        &self,
        version: Option<&str>,
        progress: impl Fn(&str) + Send + Sync,
    ) -> Result<(), String> {
        super::antigravity_install::update(&self.0, version, progress).await
    }

    fn installation_gate(&self, driver: &str) -> Arc<tokio::sync::RwLock<()>> {
        self.0.providers.updates.gate(driver)
    }

    fn updates(&self) -> &Updates {
        &self.0.providers.updates
    }

    fn changed(&self) {
        let _ = self.0.providers.changes.send(Value::Null);
    }

    async fn recipients(&self, instance_id: &str, driver: &str, target: &str) -> Vec<String> {
        let mut ids = vec![instance_id.to_owned()];
        for (id, kind) in super::listed_instances(&self.0) {
            if id != instance_id
                && kind == driver
                && super::instance_config(&self.0, &id, driver).enabled
                && self
                    .capabilities(&id, driver)
                    .await
                    .and_then(|caps| caps.update)
                    .is_some_and(|update| installation_target(driver, &update) == target)
            {
                ids.push(id);
            }
        }
        ids
    }

    async fn capabilities(&self, instance_id: &str, driver: &str) -> Option<Capabilities> {
        let cfg = super::instance_config(&self.0, instance_id, driver);
        if cfg.driver != driver
            || !super::listed_instances(&self.0)
                .iter()
                .any(|(id, kind)| id == instance_id && kind == driver)
        {
            return None;
        }
        super::installation::capabilities(&self.0, &cfg).await
    }

    async fn providers(&self) -> Value {
        self.0.server_config()["providers"].clone()
    }

    async fn refresh(&self, instance_id: &str) -> Option<Value> {
        let input = json!({"instanceId": instance_id});
        match super::turn::driver_for_instance(&self.0, instance_id).as_str() {
            "codex" => {
                crate::codex_catalog::refresh(&self.0, &input).await;
            }
            "claudeAgent" => {
                crate::claude::refresh_live(&self.0, &input).await;
            }
            _ => {
                self.0
                    .providers
                    .refresh_instance(&self.0, instance_id)
                    .await
            }
        }
        self.row(instance_id)
    }

    async fn refresh_after_update(&self, driver: &str, instance_id: &str) -> Option<Value> {
        for (id, kind) in super::listed_instances(&self.0) {
            if kind == driver
                && (id == instance_id || super::instance_config(&self.0, &id, driver).enabled)
            {
                if let Some(caps) = self.capabilities(&id, driver).await {
                    maintenance::invalidate_latest(&caps);
                }
                self.refresh(&id).await;
            }
        }
        self.row(instance_id)
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[tokio::test]
    async fn installer_exit_code_is_used_without_publishing_its_output() {
        #[cfg(windows)]
        let (executable, args) = ("cmd.exe", vec!["/D", "/C", "exit", "7"]);
        #[cfg(not(windows))]
        let (executable, args) = ("sh", vec!["-c", "exit 7"]);
        let command = Update {
            executable: executable.to_owned(),
            args: args.into_iter().map(str::to_owned).collect(),
            command: String::new(),
            lock_key: String::new(),
            env: None,
        };
        assert_eq!(run_command(&command).await, Ok(Some(7)));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A registry with one `pi` instance per entry of `caps`, whose version
    /// after an update is what its update script wrote to `version`.
    struct FakeHost {
        gate: Arc<tokio::sync::RwLock<()>>,
        updates: Updates,
        caps: HashMap<String, Capabilities>,
        version: PathBuf,
        checked_at: Mutex<u32>,
        fresh_check: bool,
    }

    impl FakeHost {
        fn row(&self, instance_id: &str) -> Value {
            let version = std::fs::read_to_string(&self.version)
                .unwrap_or_else(|_| "1.0.0".into())
                .trim()
                .to_owned();
            json!({
                "instanceId": instance_id,
                "driver": "pi",
                "enabled": true,
                "installed": true,
                "version": version,
                "status": "ready",
                "auth": {"status": "authenticated"},
                "checkedAt": format!("2026-01-01T00:00:{:02}.000Z", *self.checked_at.lock().unwrap()),
            })
        }

        fn check(&self) {
            *self.checked_at.lock().unwrap() += 1;
        }
    }

    impl Host for FakeHost {
        fn installation_gate(&self, _: &str) -> Arc<tokio::sync::RwLock<()>> {
            self.gate.clone()
        }

        fn updates(&self) -> &Updates {
            &self.updates
        }

        fn changed(&self) {}

        async fn capabilities(&self, id: &str, driver: &str) -> Option<Capabilities> {
            (driver == "pi")
                .then(|| self.caps.get(id).cloned())
                .flatten()
        }

        async fn providers(&self) -> Value {
            let mut ids: Vec<_> = self.caps.keys().collect();
            ids.sort();
            ids.into_iter()
                .map(|id| self.updates.apply(id, self.row(id)))
                .collect()
        }

        async fn refresh(&self, instance_id: &str) -> Option<Value> {
            if self.fresh_check {
                self.check();
            }
            Some(self.row(instance_id))
        }

        async fn refresh_after_update(&self, _: &str, instance_id: &str) -> Option<Value> {
            self.check();
            Some(self.row(instance_id))
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn script(&self, name: &str, body: &str) -> String {
            let path = self.dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        }

        fn version(&self) -> PathBuf {
            self.dir.path().join("version")
        }

        /// Capabilities that run `executable`, with `2.0.0` as the latest
        /// version and a lock key no other test shares.
        fn caps(&self, executable: &str, lock: &str) -> Capabilities {
            Capabilities {
                update: Some(Update {
                    command: executable.to_owned(),
                    executable: executable.to_owned(),
                    args: vec![],
                    lock_key: format!("test:{}:{lock}", self.dir.path().display()),
                    env: Some(
                        [("VERSION_FILE".into(), self.version().display().to_string())].into(),
                    ),
                }),
                latest: Some(Some("2.0.0".into())),
                ..Default::default()
            }
        }

        fn host(&self, caps: Vec<(&str, Capabilities)>) -> Arc<FakeHost> {
            Arc::new(FakeHost {
                gate: Default::default(),
                updates: Updates::default(),
                caps: caps
                    .into_iter()
                    .map(|(id, caps)| (id.to_owned(), caps))
                    .collect(),
                version: self.version(),
                checked_at: Mutex::new(0),
                fresh_check: false,
            })
        }
    }

    fn state_of(reply: &Value, instance_id: &str) -> Value {
        reply["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["instanceId"] == instance_id)
            .unwrap()["updateState"]
            .clone()
    }

    #[tokio::test]
    async fn an_update_that_installs_the_latest_version_succeeds() {
        let fixture = Fixture::new();
        let script = fixture.script(
            "update",
            "echo 'added 1 package'\necho 2.0.0 > \"$VERSION_FILE\"",
        );
        let host = fixture.host(vec![("pi", fixture.caps(&script, "ok"))]);
        let reply = run(host.clone(), &json!({"provider": "pi"})).await.unwrap();
        let state = state_of(&reply, "pi");
        assert_eq!(state["status"], "succeeded");
        assert_eq!(state["message"], "Provider updated.");
        assert!(state["output"].is_null());
        assert!(state["startedAt"].is_string() && state["finishedAt"].is_string());
        assert!(!host.updates.running.lock().unwrap().contains_key("pi"));
    }

    #[tokio::test]
    async fn an_update_that_leaves_the_old_version_is_unchanged() {
        let fixture = Fixture::new();
        let script = fixture.script("update", "true");
        let host = fixture.host(vec![("pi", fixture.caps(&script, "same"))]);
        let reply = run(host, &json!({"provider": "pi"})).await.unwrap();
        let state = state_of(&reply, "pi");
        assert_eq!(state["status"], "unchanged");
        assert_eq!(
            state["message"],
            "Update command completed, but T3 Code still detects an outdated provider version."
        );
    }

    #[tokio::test]
    async fn a_failing_command_fails_with_its_error_line() {
        let fixture = Fixture::new();
        let script = fixture.script(
            "update",
            "echo progress\necho 'npm error code EACCES' >&2\necho 'Try running doctor' >&2\nexit 3",
        );
        let host = fixture.host(vec![("pi", fixture.caps(&script, "fail"))]);
        let reply = run(host, &json!({"provider": "pi"})).await.unwrap();
        let state = state_of(&reply, "pi");
        assert_eq!(state["status"], "failed");
        assert_eq!(state["message"], "Update command exited with code 3.");
        assert!(state["output"].is_null());
    }

    #[tokio::test]
    async fn a_missing_executable_fails() {
        let fixture = Fixture::new();
        let missing = fixture.dir.path().join("missing").display().to_string();
        let host = fixture.host(vec![("pi", fixture.caps(&missing, "missing"))]);
        let reply = run(host, &json!({"provider": "pi"})).await.unwrap();
        let state = state_of(&reply, "pi");
        assert_eq!(state["status"], "failed");
        assert!(state["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Failed to run update command {missing}: ")));
    }

    #[tokio::test]
    async fn a_current_provider_is_not_updated_again() {
        let fixture = Fixture::new();
        std::fs::write(fixture.version(), "2.0.0").unwrap();
        let marker = fixture.dir.path().join("ran");
        let script = fixture.script("update", &format!("touch {}", marker.display()));
        let mut host = fixture.host(vec![("pi", fixture.caps(&script, "current"))]);
        Arc::get_mut(&mut host).unwrap().fresh_check = true;
        let reply = run(host, &json!({"provider": "pi"})).await.unwrap();
        let state = state_of(&reply, "pi");
        assert_eq!(state["status"], "succeeded");
        assert_eq!(state["message"], "Already up to date.");
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn providers_without_an_update_command_are_refused() {
        let fixture = Fixture::new();
        let host = fixture.host(vec![("pi", maintenance::manual(Some("pi"), None))]);
        let unsupported = json!({
            "_tag": "ServerProviderUpdateError",
            "provider": "pi",
            "reason": UNSUPPORTED,
        });
        assert_eq!(
            run(host.clone(), &json!({"provider": "pi"})).await,
            Err(unsupported.clone())
        );
        assert_eq!(
            run(
                host.clone(),
                &json!({"provider": "pi", "instanceId": "other"})
            )
            .await,
            Err(unsupported)
        );
        assert_eq!(
            run(host, &json!({"provider": "codex", "instanceId": "pi"}))
                .await
                .unwrap_err()["provider"],
            "codex"
        );
    }

    #[tokio::test]
    async fn unavailable_machine_lock_fails_without_running_the_installer() {
        let f = Fixture::new();
        let script = f.script("update", "echo 2.0.0 > \"$VERSION_FILE\"");
        let caps = f.caps(&script, "blocked");
        let path = MachineLock::path(&caps.update.as_ref().unwrap().lock_key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(f.dir.path(), &path).unwrap();
        let host = f.host(vec![("pi", caps)]);
        let result = run(host, &json!({"provider":"pi"})).await.unwrap();
        assert_eq!(state_of(&result, "pi")["status"], "failed");
        assert!(!f.version().exists());
        assert!(path.is_symlink());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn installation_waits_for_a_running_turn() {
        let fixture = Fixture::new();
        let script = fixture.script("update", "echo 2.0.0 > \"$VERSION_FILE\"");
        let host = fixture.host(vec![("pi", fixture.caps(&script, "pi"))]);
        let turn = host.gate.read().await;
        let params = json!({"provider":"pi"});
        let update = run(host.clone(), &params);
        tokio::pin!(update);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut update)
                .await
                .is_err()
        );
        assert!(!fixture.version().exists());
        drop(turn);
        let reply = update.await.unwrap();
        assert_eq!(state_of(&reply, "pi")["status"], "succeeded");
    }

    #[tokio::test]
    async fn updates_of_one_installation_run_one_at_a_time() {
        let fixture = Fixture::new();
        let log = fixture.dir.path().join("log");
        let release = fixture.dir.path().join("release");
        let script = fixture.script(
            "update",
            &format!(
                "echo \"start $1\" >> {log}\nwhile [ ! -e {release} ]; do sleep 0.05; done\necho \"end $1\" >> {log}",
                log = log.display(),
                release = release.display(),
            ),
        );
        let caps = |id: &str| {
            let mut caps = fixture.caps(&script, "shared");
            caps.update.as_mut().unwrap().args = vec![id.to_owned()];
            caps
        };
        let host = fixture.host(vec![
            ("a", caps("a")),
            ("alias", caps("a")),
            ("b", caps("b")),
        ]);
        let first = tokio::spawn({
            let host = host.clone();
            async move { run(host, &json!({"provider": "pi", "instanceId": "a"})).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while !std::fs::read_to_string(&log).is_ok_and(|l| l.contains("start a")) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("first installer never started");
        let alias = run(host.clone(), &json!({"provider":"pi","instanceId":"alias"})).await;
        assert_eq!(alias.unwrap_err()["reason"], ALREADY_RUNNING);
        let second = tokio::spawn({
            let host = host.clone();
            async move { run(host, &json!({"provider": "pi", "instanceId": "b"})).await }
        });
        let again = run(host.clone(), &json!({"provider": "pi", "instanceId": "a"})).await;
        assert_eq!(again.unwrap_err()["reason"], ALREADY_RUNNING);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let providers = host.providers().await;
        assert_eq!(providers[0]["updateState"]["status"], "running");
        assert_eq!(providers[2]["updateState"]["status"], "queued");
        std::fs::write(&release, "").unwrap();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "start a\nend a\nstart b\nend b\n"
        );
    }

    #[test]
    fn a_check_at_the_latest_version_clears_a_failed_update() {
        let updates = Updates::default();
        let failed = update_state("failed", None, None, Some("x"), None);
        updates.set("pi", failed.clone(), None);
        updates.settle_with(
            "pi",
            &json!({"versionAdvisory": {"status": "behind_latest"}}),
        );
        assert_eq!(updates.apply("pi", json!({}))["updateState"], failed);
        updates.settle_with("pi", &json!({"versionAdvisory": {"status": "current"}}));
        assert!(updates.apply("pi", json!({})).get("updateState").is_none());
        updates.set("pi", failed, Some("1.2.3"));
        updates.settle_with("pi", &json!({"versionAdvisory": {"status": "current"}}));
        assert!(updates.apply("pi", json!({})).get("updateState").is_some());
    }

    #[test]
    fn commands_are_described_by_their_executable_name() {
        let update = Update {
            command: String::new(),
            executable: "/usr/local/bin/npm".into(),
            args: vec!["install".into(), "-g".into(), "pi@latest".into()],
            lock_key: String::new(),
            env: None,
        };
        assert_eq!(describe(&update), "npm install -g pi@latest");
    }

    /// The server refuses an instance it does not have, and its provider
    /// rows carry an instance's update state.
    #[tokio::test]
    async fn the_server_shows_update_states_on_its_provider_rows() {
        let data = tempfile::tempdir().unwrap();
        let state = AppState::new(data.path(), Vec::new()).await.unwrap();
        let refused = update_provider(&state, &json!({"provider": "nope"})).await;
        assert_eq!(refused.unwrap_err()["reason"], UNSUPPORTED);
        let running = update_state(
            "running",
            Some("2026-01-01T00:00:00.000Z"),
            None,
            Some("x"),
            None,
        );
        state
            .provider_status
            .updates
            .set("codex", running.clone(), None);
        let host = AppHost(state.clone());
        let row = |providers: &Value| host.row(providers, "codex").unwrap();
        assert_eq!(row(&host.providers().await)["updateState"], running);
        state.provider_status.updates.set(
            "codex",
            update_state("idle", None, None, None, None),
            None,
        );
        assert!(row(&host.providers().await).get("updateState").is_none());
    }
}
