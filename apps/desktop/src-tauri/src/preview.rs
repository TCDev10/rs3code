use serde::Deserialize;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn valid_preview_url(url: &str) -> Result<tauri::Url, String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("Preview URL must use http:// or https://".to_string());
    }
    trimmed
        .parse::<tauri::Url>()
        .map_err(|err| format!("Invalid preview URL {trimmed}: {err}"))
}

pub fn navigate(app: &AppHandle, url: &str) -> Result<(), String> {
    let parsed = valid_preview_url(url)?;
    if let Some(window) = app.get_webview_window("preview") {
        window
            .navigate(parsed)
            .map_err(|err| format!("Failed to navigate preview window: {err}"))?;
        let _ = window.show();
        return Ok(());
    }
    WebviewWindowBuilder::new(app, "preview", WebviewUrl::External(parsed))
        .title("rs3code Preview")
        .inner_size(960.0, 720.0)
        .build()
        .map_err(|err| format!("Failed to create preview window: {err}"))?;
    Ok(())
}

pub fn set_bounds(app: &AppHandle, bounds: PreviewBounds) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("preview") {
        let _ = window.set_position(LogicalPosition::new(bounds.x, bounds.y));
        let _ = window.set_size(LogicalSize::new(
            bounds.width.max(120.0),
            bounds.height.max(120.0),
        ));
        let _ = window.show();
    }
    Ok(())
}

pub fn hide(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("preview") {
        let _ = window.hide();
    }
}

pub fn close(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("preview") {
        let _ = window.close();
    }
}
