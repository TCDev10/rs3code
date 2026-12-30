use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowState {
    pub width: f64,
    pub height: f64,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 1280.0,
            height: 840.0,
            x: None,
            y: None,
            maximized: true,
        }
    }
}

pub fn window_state_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("window-state.json")
}

pub fn load_window_state(app_data_dir: &Path) -> WindowState {
    let path = window_state_path(app_data_dir);
    let Ok(raw) = fs::read_to_string(path) else {
        return WindowState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_window_state(app_data_dir: &Path, state: &WindowState) {
    if fs::create_dir_all(app_data_dir).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = fs::write(window_state_path(app_data_dir), json);
    }
}

pub fn client_settings_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("client-settings.json")
}

pub fn load_client_settings(app_data_dir: &Path) -> Result<Option<Value>, String> {
    let path = client_settings_path(app_data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|err| {
        format!(
            "Failed to read client settings at {}: {err}",
            path.display()
        )
    })?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|err| format!("Failed to parse client settings JSON: {err}"))?;
    Ok(Some(value))
}

pub fn save_client_settings(app_data_dir: &Path, settings: &Value) -> Result<(), String> {
    fs::create_dir_all(app_data_dir).map_err(|err| {
        format!(
            "Failed to create app data dir {}: {err}",
            app_data_dir.display()
        )
    })?;
    let json = serde_json::to_string_pretty(settings)
        .map_err(|err| format!("Failed to serialize client settings: {err}"))?;
    let path = client_settings_path(app_data_dir);
    fs::write(&path, json).map_err(|err| {
        format!(
            "Failed to write client settings to {}: {err}",
            path.display()
        )
    })?;
    Ok(())
}
