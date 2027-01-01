use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct UpdateManager {
    pub channel: String,
    pub status: String,
    pub available_version: Option<String>,
    pub downloaded_path: Option<String>,
    pub message: Option<String>,
}

impl Default for UpdateManager {
    fn default() -> Self {
        Self {
            channel: "latest".to_string(),
            status: "idle".to_string(),
            available_version: None,
            downloaded_path: None,
            message: None,
        }
    }
}

impl UpdateManager {
    pub fn state_json(&self, current_version: &str, arch: &str) -> Value {
        json!({
            "enabled": true,
            "status": self.status,
            "channel": self.channel,
            "currentVersion": current_version,
            "hostArch": arch,
            "appArch": arch,
            "runningUnderArm64Translation": false,
            "availableVersion": self.available_version,
            "downloadedVersion": self.downloaded_path.as_ref().and(self.available_version.clone()),
            "releaseNotes": [],
            "omittedReleaseCount": 0,
            "downloadPercent": if self.downloaded_path.is_some() { json!(100) } else { Value::Null },
            "checkedAt": Value::Null,
            "message": self.message,
            "errorContext": Value::Null,
            "canRetry": self.status == "error",
        })
    }

    pub fn set_channel(&mut self, channel: &str) {
        self.channel = match channel.trim() {
            "beta" => "beta".to_string(),
            "stable" => "stable".to_string(),
            _ => "latest".to_string(),
        };
    }

    pub fn check_for_update(&mut self, current_version: &str) -> bool {
        self.status = "checking".to_string();
        self.message = None;
        let output = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "10",
                "-H",
                "Accept: application/vnd.github+json",
                "https://api.github.com/repos/TCDev10/rs3code/releases/latest",
            ])
            .output();

        let Ok(output) = output else {
            self.status = "error".to_string();
            self.message = Some("curl is unavailable for update checks".to_string());
            return false;
        };
        if !output.status.success() {
            self.status = "up-to-date".to_string();
            self.available_version = None;
            return true;
        }
        let Ok(payload) = serde_json::from_slice::<Value>(&output.stdout) else {
            self.status = "error".to_string();
            self.message = Some("Invalid update manifest JSON".to_string());
            return false;
        };
        let tag = payload
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_start_matches('v').to_string());
        if let Some(latest) = tag.filter(|t| !t.is_empty() && t != current_version) {
            self.status = "available".to_string();
            self.available_version = Some(latest);
        } else {
            self.status = "up-to-date".to_string();
            self.available_version = None;
        }
        true
    }

    pub fn download_update(&mut self, app_data_dir: &Path) -> Result<bool, String> {
        let Some(version) = self.available_version.clone() else {
            return Ok(false);
        };
        let dir = app_data_dir.join("updates");
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let target = dir.join(format!("rs3code_{version}_x64-setup.exe"));
        let url = format!(
            "https://github.com/TCDev10/rs3code/releases/download/v{version}/rs3code_{version}_x64-setup.exe"
        );
        let status = Command::new("curl")
            .args(["-fsSL", "-o", &target.to_string_lossy(), &url])
            .status()
            .map_err(|err| format!("Failed to download update: {err}"))?;
        if !status.success() {
            self.status = "error".to_string();
            self.message = Some("Update download failed".to_string());
            return Ok(false);
        }
        self.downloaded_path = Some(target.to_string_lossy().into_owned());
        self.status = "downloaded".to_string();
        Ok(true)
    }

    pub fn install_update(&mut self) -> Result<bool, String> {
        let Some(path) = self.downloaded_path.clone() else {
            return Ok(false);
        };
        #[cfg(target_os = "windows")]
        {
            Command::new(&path)
                .spawn()
                .map_err(|err| format!("Failed to launch installer: {err}"))?;
            return Ok(true);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = path;
            Ok(false)
        }
    }
}
