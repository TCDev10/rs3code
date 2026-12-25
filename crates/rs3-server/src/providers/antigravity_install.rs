use super::{maintenance, AppState, InstanceConfig, ProcessEnv};
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub(super) const MANAGED_LOCK: &str = "antigravity-managed";
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MANIFEST: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

pub(super) struct Release {
    pub version: String,
    url: String,
    sha512: String,
}

struct Target {
    platform: &'static str,
    arch: &'static str,
    musl: &'static str,
}

impl Target {
    fn current() -> Option<Self> {
        Some(Self {
            platform: match std::env::consts::OS {
                "macos" => "darwin",
                "windows" => "windows",
                "linux" => "linux",
                _ => return None,
            },
            arch: match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                _ => return None,
            },
            musl: if cfg!(target_env = "musl") {
                "_musl"
            } else {
                ""
            },
        })
    }

    fn executable(&self) -> &'static str {
        if self.platform == "windows" {
            "agy.exe"
        } else {
            "antigravity"
        }
    }

    fn root(&self, state: &AppState) -> PathBuf {
        let platform = if self.platform == "windows" {
            "win32"
        } else {
            self.platform
        };
        state
            .t3_home
            .join("tools")
            .join("antigravity-acp")
            .join(format!("{platform}-{}", self.arch))
    }

    fn release(&self, manifest: &Value) -> Option<Release> {
        let version = manifest["version"].as_str()?;
        let url = manifest["url"].as_str()?;
        let checksum = manifest["sha512"].as_str()?;
        if !valid_version(version)
            || checksum.len() != 128
            || !checksum.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let (build, path) = url
            .strip_prefix(&format!(
                "https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-"
            ))?
            .split_once('/')?;
        if build.is_empty() || !build.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let os = if self.platform == "darwin" {
            "mac"
        } else {
            self.platform
        };
        let folder_cpu = if self.arch == "arm64" { "arm" } else { "x64" };
        let folder_suffix = if self.musl.is_empty() { "" } else { "-musl" };
        let ext = if self.platform == "windows" {
            "exe"
        } else {
            "tar.gz"
        };
        let expected = format!(
            "{}-{folder_cpu}{folder_suffix}/cli_{os}_{}{}.{ext}",
            self.platform, self.arch, self.musl
        );
        (path == expected).then(|| Release {
            version: version.into(),
            url: url.into(),
            sha512: checksum.to_ascii_lowercase(),
        })
    }
}

fn valid_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) async fn channel() -> Option<Release> {
    let target = Target::current()?;
    let arch = if target.arch == "x64" {
        "amd64"
    } else {
        target.arch
    };
    let url = format!("{MANIFEST}/{}_{arch}{}.json", target.platform, target.musl);
    let response = super::http_client()
        .get(url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    target.release(&response.json().await.ok()?)
}

fn regular(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

fn record(path: &Path) -> Option<Value> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 8192 {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn complete_release(versions: &Path, id: &str, name: &str) -> Option<(PathBuf, String)> {
    if id.len() != 64 || !id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let dir = versions.join(id);
    if !directory(&dir) {
        return None;
    }
    let rec = record(&dir.join(".install-complete.json"))?;
    let path = dir.join(name);
    let meta = path.symlink_metadata().ok()?;
    let version = rec["version"].as_str()?;
    (rec["releaseId"] == id
        && rec["executable"]["name"] == name
        && valid_version(version)
        && meta.is_file()
        && Some(meta.len()) == rec["executable"]["bytes"].as_u64()
        && meta.len() > 0
        && meta.len() <= MAX_BYTES
        && super::is_executable(&path))
    .then(|| (path, version.into()))
}

fn active(state: &AppState) -> Option<(PathBuf, String)> {
    let target = Target::current()?;
    let root = target.root(state);
    let versions = root.join("versions");
    if !directory(&root) || !directory(&versions) {
        return None;
    }
    let active = record(&root.join("active.json"))?;
    complete_release(
        &versions,
        active["releaseId"].as_str()?,
        target.executable(),
    )
}

pub(super) fn binary(state: &AppState, cfg: &InstanceConfig) -> String {
    if let Some(path) = cfg.string("binaryPath").filter(|p| p != "agy") {
        return path;
    }
    active(state)
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agy".into())
}

pub(super) fn maintenance(
    state: &AppState,
    cfg: &InstanceConfig,
    env: &ProcessEnv,
) -> Option<maintenance::Capabilities> {
    if cfg.string("binaryPath").is_some_and(|p| p != "agy") {
        return None;
    }
    let managed = active(state);
    let update = if managed.is_some() {
        maintenance::Update {
            executable: String::new(),
            args: Vec::new(),
            lock_key: MANAGED_LOCK.into(),
            command: "Install the latest Antigravity runtime".into(),
            env: None,
        }
    } else {
        let context = maintenance::context("agy", env)?;
        let home = super::process::home_dir();
        let official = if cfg!(windows) {
            let root = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData").join("Local"));
            root.join("agy").join("bin").join("agy.exe")
        } else {
            home.join(".local").join("bin").join("agy")
        };
        let actual = Path::new(&context.real_command_path);
        if !regular(&official)
            || official.canonicalize().ok()? != actual.canonicalize().ok()?
            || maintenance::is_nix_store(&context.real_command_path)
            || std::fs::metadata(actual).ok()?.permissions().readonly()
        {
            return None;
        }
        let mut env = env.clone();
        env.retain(|key, _| !key.eq_ignore_ascii_case("AGY_CLI_DISABLE_AUTO_UPDATE"));
        maintenance::Update {
            executable: context.real_command_path.clone(),
            args: vec!["update".into()],
            lock_key: format!(
                "antigravity-path:{}",
                context
                    .real_command_path
                    .replace('\\', "/")
                    .to_ascii_lowercase()
            ),
            command: "agy update".into(),
            env: Some(env),
        }
    };
    Some(maintenance::Capabilities {
        require_verified_latest: true,
        update: Some(update),
        compare_versions: managed
            .as_ref()
            .map(|_| managed_version_order as fn(&str, &str) -> _),
        cache_key: Some("antigravity-cli-manifest".into()),
        lookup: Some(Arc::new(maintenance::Lookup::Antigravity)),
        ..Default::default()
    })
}

fn managed_version_order(current: &str, latest: &str) -> std::cmp::Ordering {
    if current == latest {
        std::cmp::Ordering::Equal
    } else {
        std::cmp::Ordering::Less
    }
}

pub(super) async fn update(
    state: &AppState,
    expected: Option<&str>,
    progress: impl Fn(&str),
) -> Result<(), String> {
    let target = Target::current().ok_or("Antigravity is unavailable on this platform.")?;
    let release = channel()
        .await
        .ok_or("Could not verify the latest Antigravity runtime.")?;
    if Some(release.version.as_str()) != expected {
        return Err("The Antigravity release changed. Refresh and try again.".into());
    }
    let root = target.root(state);
    let versions = root.join("versions");
    if !directory(&root) || !directory(&versions) {
        return Err("Could not open the managed Antigravity directory.".into());
    }
    let id = &release.sha512[..64];
    let name = target.executable();
    if complete_release(&versions, id, name).is_none() {
        let staging =
            tempfile::tempdir_in(&versions).map_err(|_| "Could not stage Antigravity.")?;
        let archive = staging.path().join("download");
        progress("Downloading the Antigravity runtime");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(45 * 60))
            .build()
            .map_err(|_| "Could not prepare the Antigravity download.")?;
        let mut response = client
            .get(&release.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| "Could not download Antigravity from Google.")?;
        let mut out = tokio::fs::File::create(&archive)
            .await
            .map_err(|_| "Could not write the Antigravity download.")?;
        let mut hash = Sha512::new();
        let mut size = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Could not download Antigravity from Google.")?
        {
            size += chunk.len() as u64;
            if size > MAX_BYTES {
                return Err("The Antigravity download exceeded its allowed size.".into());
            }
            hash.update(&chunk);
            out.write_all(&chunk)
                .await
                .map_err(|_| "Could not write the Antigravity download.")?;
        }
        out.flush()
            .await
            .map_err(|_| "Could not write the Antigravity download.")?;
        drop(out);
        if size == 0 || hex::encode(hash.finalize()) != release.sha512 {
            return Err("The Antigravity download failed its checksum check.".into());
        }
        let executable = staging.path().join(name);
        if target.platform == "windows" {
            tokio::fs::rename(&archive, &executable)
                .await
                .map_err(|_| "Could not stage the Antigravity executable.")?;
        } else {
            progress("Extracting the verified Antigravity runtime");
            extract(&archive, &executable, name).await?;
            tokio::fs::remove_file(&archive)
                .await
                .map_err(|_| "Could not clear the Antigravity download.")?;
        }
        progress("Verifying the Antigravity runtime");
        let (_, installed) = super::probe::version_of(&executable.to_string_lossy())
            .await
            .map_err(|_| "The downloaded Antigravity runtime could not start.")?;
        if installed.as_deref() != Some(&release.version) {
            return Err(
                "The downloaded runtime did not identify as the expected Antigravity release."
                    .into(),
            );
        }
        let bytes = tokio::fs::metadata(&executable)
            .await
            .map_err(|_| "Could not verify Antigravity.")?
            .len();
        tokio::fs::write(staging.path().join(".install-complete.json"), json!({
            "releaseId": id, "version": release.version, "executable": {"name": name, "bytes": bytes}
        }).to_string()).await.map_err(|_| "Could not record the Antigravity installation.")?;
        tokio::fs::rename(staging.path(), versions.join(id))
            .await
            .map_err(|_| "Could not publish the Antigravity runtime.")?;
    }
    let (_, version) = complete_release(&versions, id, name)
        .ok_or("Could not verify the staged Antigravity runtime.")?;
    if version != release.version {
        return Err("Antigravity release record did not match the download.".into());
    }
    progress("Activating the Antigravity runtime");
    let mut pointer = tempfile::NamedTempFile::new_in(&root)
        .map_err(|_| "Could not stage Antigravity activation.")?;
    std::io::Write::write_all(
        &mut pointer,
        json!({"releaseId": id}).to_string().as_bytes(),
    )
    .map_err(|_| "Could not stage Antigravity activation.")?;
    pointer
        .persist(root.join("active.json"))
        .map_err(|_| "Could not activate the Antigravity runtime.")?;
    Ok(())
}

async fn extract(archive: &Path, executable: &Path, name: &str) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    let archive = archive
        .to_str()
        .ok_or("Invalid Antigravity archive path.")?;
    for (flag, expected) in [("-tzf", name), ("-tvzf", "-")] {
        let list = super::process::run_cmd("tar", &[flag, archive], None, &[], 10_000).await?;
        let matches = if flag == "-tzf" {
            list.stdout.trim() == expected
        } else {
            list.stdout.starts_with(expected) && list.stdout.lines().count() == 1
        };
        if list.code != 0 || !matches {
            return Err("The Antigravity archive must contain one regular executable.".into());
        }
    }
    let mut child = tokio::process::Command::new("tar")
        .args(["-xOzf", archive, name])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Could not extract Antigravity.")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("Could not extract Antigravity.")?
        .take(MAX_BYTES + 1);
    let mut out = tokio::fs::File::create(executable)
        .await
        .map_err(|_| "Could not extract Antigravity.")?;
    let bytes = tokio::io::copy(&mut stdout, &mut out)
        .await
        .map_err(|_| "Could not extract Antigravity.")?;
    if bytes == 0 || bytes > MAX_BYTES || !child.wait().await.is_ok_and(|status| status.success()) {
        return Err("Could not extract the Antigravity executable.".into());
    }
    out.flush()
        .await
        .map_err(|_| "Could not extract Antigravity.")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o555))
            .await
            .map_err(|_| "Could not make Antigravity executable.")?;
    }
    Ok(())
}

fn profile(state: &AppState, instance: &str) -> PathBuf {
    use sha2::Sha256;
    state
        .t3_home
        .join("userdata")
        .join("providers")
        .join("antigravity")
        .join(hex::encode(Sha256::digest(instance.as_bytes())))
}

fn antigravity_env() -> ProcessEnv {
    std::env::vars()
        .filter(|(key, _)| {
            !matches!(
                key.to_ascii_uppercase().as_str(),
                "GOOGLE_API_KEY"
                    | "GEMINI_API_KEY"
                    | "GOOGLE_APPLICATION_CREDENTIALS"
                    | "GOOGLE_CLOUD_PROJECT"
                    | "GEMINI_HOME"
                    | "AGY_ACP_FORCE_FILE_STORAGE"
                    | "AGY_ACP_ENABLE_OAUTH"
            )
        })
        .collect()
}

pub(super) fn session_env(state: &AppState, instance: &str) -> Result<ProcessEnv, String> {
    let path = profile(state, instance);
    std::fs::create_dir_all(&path).map_err(|_| "Could not open the Antigravity profile.")?;
    let mut env = antigravity_env();
    env.insert("GEMINI_HOME".into(), path.to_string_lossy().into_owned());
    env.insert("AGY_ACP_FORCE_FILE_STORAGE".into(), "1".into());
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
    env.entry("SSH_CONNECTION".into())
        .or_insert_with(|| "127.0.0.1 0 127.0.0.1 0".into());
    let config = super::instance_config(state, instance, "antigravity");
    if matches!(config.config["authMethod"].as_str(), Some("gemini-api-key")) {
        if let Some(key) = config.string("apiKey") {
            env.insert("GEMINI_API_KEY".into(), key);
        }
    }
    Ok(env)
}

pub(super) async fn usage(state: &AppState, cfg: &InstanceConfig, row: &Value) -> Value {
    let checked = super::now_iso();
    let unavailable = |reason: &str, message: &str| {
        json!({
            "checkedAt":checked,"windows":[],"unavailable":{"reason":reason,"message":message},
        })
    };
    let oauth = cfg.config["authMethod"]
        .as_str()
        .unwrap_or("oauth-personal");
    if !matches!(oauth, "oauth-personal" | "oauth-business") {
        return unavailable("unsupported", "Account quota requires Google sign-in.");
    }
    if row["version"]
        .as_str()
        .is_some_and(|version| maintenance::compare_semver(version, "1.5.22").is_lt())
    {
        return unavailable(
            "unsupported",
            "Update Antigravity to 1.5.22 or newer to see limits.",
        );
    }
    let profile = profile(state, &cfg.instance_id);
    let source = profile
        .join("antigravity-acp")
        .join("antigravity-oauth-token");
    if !source.is_file() && oauth != "oauth-personal" {
        return unavailable(
            "unsupported",
            "Sign in with Google to see Antigravity limits.",
        );
    }
    let result = async {
        let home = tempfile::tempdir_in(&state.t3_home).ok()?;
        let mut env = antigravity_env();
        if source.is_file() {
            let target = home.path().join(".gemini").join("antigravity-cli");
            tokio::fs::create_dir_all(&target).await.ok()?;
            let destination = target.join("antigravity-oauth-token");
            tokio::fs::copy(&source, &destination).await.ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o600))
                    .await
                    .ok()?;
            }
            env.insert("HOME".into(), home.path().to_string_lossy().into_owned());
            env.insert(
                "USERPROFILE".into(),
                home.path().to_string_lossy().into_owned(),
            );
        }
        env.insert("AGY_ACP_FORCE_FILE_STORAGE".into(), "1".into());
        env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
        env.entry("SSH_CONNECTION".into())
            .or_insert_with(|| "127.0.0.1 0 127.0.0.1 0".into());
        let child = super::process::command_for(&binary(state, cfg))
            .args(["usage", "--json"])
            .env_clear()
            .envs(env)
            .current_dir(home.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
                .await
                .ok()?
                .ok()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.to_ascii_lowercase().contains("please sign in") {
                return Some(unavailable(
                    "unsupported",
                    "Sign in with Google to see Antigravity limits.",
                ));
            }
            return None;
        }
        let data = serde_json::from_slice::<Value>(&output.stdout).ok()?;
        map_usage(&data, &checked)
    }
    .await;
    result.unwrap_or_else(|| {
        unavailable(
            "probeFailed",
            "Could not read Antigravity limits. Refresh provider status to retry.",
        )
    })
}

fn map_usage(data: &Value, checked: &str) -> Option<Value> {
    if data["status"] != "SUCCESS" || data["command"]["name"] != "usage" {
        return None;
    }
    let mut windows = Vec::new();
    for group in data
        .get("command")?
        .get("data")?
        .get("groups")?
        .as_array()?
    {
        let group_name = group["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Antigravity");
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let (Some(id), Some(fraction)) = (
                bucket["id"].as_str().filter(|id| !id.is_empty()),
                bucket["remaining_fraction"].as_f64(),
            ) else {
                continue;
            };
            let (kind, label, minutes) = match bucket["window"].as_str() {
                Some("5h") => ("session", "5-hour", Some(300)),
                Some("weekly") => ("weekly", "Weekly", Some(10080)),
                _ => (
                    "other",
                    bucket["name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("Quota"),
                    None,
                ),
            };
            let mut window = json!({"id":id,"kind":kind,"label":format!("{group_name} · {label}"),"usedPercent":((1.0-fraction)*100.0).clamp(0.0,100.0)});
            if let Some(minutes) = minutes {
                window["windowDurationMins"] = json!(minutes);
            }
            if let Some(reset) = bucket["reset_time"]
                .as_str()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .filter(|time| time.timestamp() > 0)
            {
                window["resetsAt"] = json!(super::super::auth::iso(reset.timestamp_millis()));
            }
            windows.push(window);
        }
    }
    (!windows.is_empty()).then(|| json!({"checkedAt":checked,"windows":windows}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_quota_preserves_bucket_identity_and_ignores_epoch_reset() {
        let checked = "2026-12-01T10:00:00.000Z";
        let data = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{
            "name":"Gemini","buckets":[
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.75,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"gemini-week","window":"weekly","remaining_fraction":0.2,"reset_time":"2026-12-07T10:00:00Z"}
            ]
        }]}}});
        let usage = map_usage(&data, checked).unwrap();
        assert_eq!(usage["windows"][0]["id"], "gemini-5h");
        assert_eq!(usage["windows"][0]["usedPercent"], json!(25.0));
        assert!(usage["windows"][0].get("resetsAt").is_none());
        assert_eq!(usage["windows"][1]["resetsAt"], "2026-12-07T10:00:00.000Z");
    }
}
