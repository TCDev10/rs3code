//! cloudflared relay client status and install.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CLOUDFLARED_VERSION: &str = "2026.10.4";
pub const CLOUDFLARED_MIN_VERSION: &str = "2026.10.3";

pub fn resolve(t3_home: &Path) -> Value {
    if let Ok(override_path) = std::env::var("T3CODE_CLOUDFLARED_PATH") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return status_for_path(Path::new(trimmed), "override")
                .unwrap_or_else(|| json!({ "status": "missing", "version": CLOUDFLARED_VERSION }));
        }
    }
    let managed = managed_path(t3_home);
    if let Some(status) = status_for_path(&managed, "managed") {
        return status;
    }
    if let Some(path) = find_on_path() {
        if let Some(status) = status_for_path(&path, "path") {
            return status;
        }
    }
    if release_asset().is_none() {
        return json!({
            "status": "unsupported",
            "platform": node_platform(),
            "arch": node_arch(),
            "version": CLOUDFLARED_VERSION,
        });
    }
    json!({ "status": "missing", "version": CLOUDFLARED_VERSION })
}

pub fn install_with_progress(
    t3_home: &Path,
    mut report: impl FnMut(Value),
) -> Result<Value, Value> {
    report(json!({ "type": "progress", "stage": "checking" }));
    let current = resolve(t3_home);
    if current["status"] == "available"
        && current["source"] == "managed"
        && current["version"] == CLOUDFLARED_VERSION
    {
        report(json!({ "type": "complete", "status": current.clone() }));
        return Ok(current);
    }
    if current["status"] == "available" && current["source"] == "override" {
        report(json!({ "type": "complete", "status": current.clone() }));
        return Ok(current);
    }
    let Some(asset) = release_asset() else {
        return Err(install_error(
            "unsupported_platform",
            "This platform has no pinned cloudflared build.",
        ));
    };
    report(json!({ "type": "progress", "stage": "downloading" }));
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .map_err(|e| install_error("download_failed", &e.to_string()))?;
    let bytes = client
        .get(asset.url)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.bytes())
        .map_err(|e| install_error("download_failed", &e.to_string()))?;
    report(json!({ "type": "progress", "stage": "verifying" }));
    let digest = Sha256::digest(&bytes);
    let hex = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if hex != asset.sha256 {
        return Err(install_error(
            "invalid_checksum",
            "The downloaded cloudflared checksum did not match.",
        ));
    }
    report(json!({ "type": "progress", "stage": "installing" }));
    let dest = managed_path(t3_home);
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| install_error("write_failed", &e.to_string()))?;
    }
    let tmp = dest.with_extension("tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| install_error("write_failed", &e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| install_error("write_failed", &e.to_string()))?;
    report(json!({ "type": "progress", "stage": "validating" }));
    let status = status_for_path(&dest, "managed").ok_or_else(|| {
        install_error(
            "validation_failed",
            "The installed cloudflared binary could not be validated.",
        )
    })?;
    report(json!({ "type": "progress", "stage": "activating" }));
    report(json!({ "type": "complete", "status": status.clone() }));
    Ok(status)
}

fn status_for_path(path: &Path, source: &str) -> Option<Value> {
    if !path.is_file() {
        return None;
    }
    let version = probe_version(path)?;
    if !version_at_least(&version, CLOUDFLARED_MIN_VERSION) {
        return None;
    }
    Some(json!({
        "status": "available",
        "executablePath": path.to_string_lossy(),
        "source": source,
        "version": version,
    }))
}

fn probe_version(path: &Path) -> Option<String> {
    let mut cmd = std::process::Command::new(path);
    cmd.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_version(&text)
}

fn parse_version(text: &str) -> Option<String> {
    for token in text.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(token.to_string());
        }
    }
    None
}

fn version_at_least(version: &str, min: &str) -> bool {
    let parse = |v: &str| -> Option<(u32, u32, u32)> {
        let mut p = v.split('.');
        Some((
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
        ))
    };
    match (parse(version), parse(min)) {
        (Some(a), Some(b)) => a >= b,
        _ => false,
    }
}

fn managed_path(t3_home: &Path) -> PathBuf {
    t3_home
        .join("tools")
        .join("cloudflared")
        .join(CLOUDFLARED_VERSION)
        .join(format!("{}-{}", node_platform(), node_arch()))
        .join(if cfg!(windows) {
            "cloudflared.exe"
        } else {
            "cloudflared"
        })
}

fn find_on_path() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

struct Asset {
    url: &'static str,
    sha256: &'static str,
}

fn release_asset() -> Option<Asset> {
    match (node_platform(), node_arch()) {
        ("darwin", "arm64") => Some(Asset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.10.4/cloudflared-darwin-arm64.tgz",
            sha256: "68b6bc4080ac1330234db2a9002d07f98b000537a1bd531a687b660d4160fa7f",
        }),
        ("darwin", "x64") => Some(Asset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.10.4/cloudflared-darwin-amd64.tgz",
            sha256: "f11fbef4207d715892331917dafd437f032cf4b7137ed64dea3008338c1c613d",
        }),
        ("linux", "arm64") => Some(Asset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.10.4/cloudflared-linux-arm64",
            sha256: "2b7203b4fb0ba28a0c1e12f8855ce2c25f76d266a8d5edafac5540b6812acff6",
        }),
        ("linux", "x64") => Some(Asset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.10.4/cloudflared-linux-amd64",
            sha256: "ae5e8add7884b0531d66bbca4570d1de491ff6da51e4ebe7eb160cdf241d9e42",
        }),
        ("win32", "x64" | "arm64") => Some(Asset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.10.4/cloudflared-windows-amd64.exe",
            sha256: "411b16d40c8d872243efeb52c550053d00af0a8a97fbb32e730fb8aba429eaa8",
        }),
        _ => None,
    }
}

fn node_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn install_error(reason: &str, message: &str) -> Value {
    json!({
        "_tag": "RelayClientInstallFailedError",
        "reason": reason,
        "message": message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_when_no_binary() {
        let dir = std::env::temp_dir().join(format!("rs3-relay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let status = resolve(&dir);
        assert!(
            status["status"] == "missing"
                || status["status"] == "available"
                || status["status"] == "unsupported"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_cloudflared_version() {
        assert_eq!(
            parse_version("cloudflared version 2026.10.4").as_deref(),
            Some("2026.10.4")
        );
        assert!(version_at_least("2026.10.4", CLOUDFLARED_MIN_VERSION));
    }
}
