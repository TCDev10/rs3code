mod bridge;
#[cfg(target_os = "macos")]
mod menu;
mod sidecar;
mod state;

use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::webview::NewWindowResponse;
use tauri::{
    AppHandle, Manager, PhysicalPosition, PhysicalSize, RunEvent, Theme, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

struct AppState {
    app_data_dir: PathBuf,
    sidecar: Mutex<Option<sidecar::SidecarState>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PickFolderOptions {
    initial_path: Option<String>,
    title: Option<String>,
}

#[tauri::command]
fn get_client_settings(state: tauri::State<'_, AppState>) -> Result<Option<Value>, String> {
    state::load_client_settings(&state.app_data_dir)
}

#[tauri::command]
fn set_client_settings(state: tauri::State<'_, AppState>, settings: Value) -> Result<(), String> {
    state::save_client_settings(&state.app_data_dir, &settings)
}

#[tauri::command]
fn pick_folder(app: AppHandle, options: Option<PickFolderOptions>) -> Option<String> {
    let mut dialog = app.dialog().file();
    if let Some(opts) = options {
        if let Some(title) = opts.title.filter(|t| !t.trim().is_empty()) {
            dialog = dialog.set_title(title);
        }
        if let Some(initial) = opts.initial_path.filter(|p| !p.trim().is_empty()) {
            dialog = dialog.set_directory(PathBuf::from(initial));
        }
    }
    dialog
        .blocking_pick_folder()
        .and_then(|path| path.into_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
fn open_external(app: AppHandle, url: String) -> bool {
    let trimmed = url.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return false;
    }
    app.opener().open_url(trimmed, None::<&str>).is_ok()
}

#[tauri::command]
fn reveal_window(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command]
fn set_theme(app: AppHandle, theme: String) {
    if let Some(window) = app.get_webview_window("main") {
        let parsed = match theme.as_str() {
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            _ => None,
        };
        let _ = window.set_theme(parsed);
    }
}

#[tauri::command]
fn window_minimize(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.minimize();
    }
}

#[tauri::command]
fn window_toggle_maximize(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_maximized().unwrap_or(false) {
            let _ = window.unmaximize();
        } else {
            let _ = window.maximize();
        }
    }
}

#[tauri::command]
fn window_close(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.close();
    }
}

#[tauri::command]
fn window_is_maximized(app: AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|window| window.is_maximized().ok())
        .unwrap_or(false)
}

#[tauri::command]
fn window_start_dragging(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.start_dragging();
    }
}

fn is_external_http_url(url: &tauri::Url, local_port: u16) -> bool {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let is_local_loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
        && url.port_or_known_default() == Some(local_port);
    !is_local_loopback
}

fn capture_window_state(window: &tauri::WebviewWindow) -> Option<state::WindowState> {
    let maximized = window.is_maximized().unwrap_or(false);
    let scale = window.scale_factor().unwrap_or(1.0);
    let size: PhysicalSize<u32> = window.inner_size().ok()?;
    let pos: Option<PhysicalPosition<i32>> = window.outer_position().ok();
    Some(state::WindowState {
        width: (size.width as f64 / scale).max(800.0),
        height: (size.height as f64 / scale).max(600.0),
        x: pos.map(|p| p.x),
        y: pos.map(|p| p.y),
        maximized,
    })
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_client_settings,
            set_client_settings,
            pick_folder,
            open_external,
            reveal_window,
            set_theme,
            window_minimize,
            window_toggle_maximize,
            window_close,
            window_is_maximized,
            window_start_dragging,
        ])
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir().map_err(|err| {
                let msg = format!("Failed to resolve application data directory: {err}");
                app.dialog()
                    .message(&msg)
                    .kind(MessageDialogKind::Error)
                    .title("rs3code failed to start")
                    .blocking_show();
                msg
            })?;

            let sidecar_state = match sidecar::start_sidecar(app.handle(), &app_data_dir) {
                Ok(state) => state,
                Err(err) => {
                    app.dialog()
                        .message(&err)
                        .kind(MessageDialogKind::Error)
                        .title("rs3code failed to start")
                        .blocking_show();
                    return Err(err.into());
                }
            };

            let port = sidecar_state.port;
            let http_base_url = sidecar_state.base_http_url();
            let ws_base_url = sidecar_state.base_ws_url();
            let bootstrap_token = sidecar_state.bootstrap_token.clone();

            app.manage(AppState {
                app_data_dir: app_data_dir.clone(),
                sidecar: Mutex::new(Some(sidecar_state)),
            });

            #[cfg(target_os = "macos")]
            {
                let app_menu = menu::build_app_menu(app.handle())?;
                app.set_menu(app_menu)?;
                app.on_menu_event(menu::handle_menu_event);
            }

            let system_locale = sys_locale::get_locale().unwrap_or_else(|| "en-US".to_string());
            let app_version = app.package_info().version.to_string();
            let bridge_script = bridge::build_desktop_bridge_script(
                &http_base_url,
                &ws_base_url,
                &bootstrap_token,
                &system_locale,
                &app_version,
            );

            let saved_window = state::load_window_state(&app_data_dir);
            let target_url: tauri::Url = http_base_url
                .parse()
                .map_err(|err| format!("Invalid local server URL {http_base_url}: {err}"))?;

            let nav_handle = app.handle().clone();
            let new_win_handle = app.handle().clone();

            let mut builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::External(target_url))
                    .title("rs3code")
                    .inner_size(
                        saved_window.width.max(800.0),
                        saved_window.height.max(600.0),
                    )
                    .min_inner_size(800.0, 600.0)
                    .initialization_script(&bridge_script)
                    .on_navigation(move |url| {
                        if is_external_http_url(url, port) {
                            let _ = nav_handle.opener().open_url(url.as_str(), None::<&str>);
                            return false;
                        }
                        true
                    })
                    .on_new_window(move |url, _features| {
                        if is_external_http_url(&url, port) {
                            let _ = new_win_handle.opener().open_url(url.as_str(), None::<&str>);
                        }
                        NewWindowResponse::Deny
                    });

            if let (Some(x), Some(y)) = (saved_window.x, saved_window.y) {
                builder = builder.position(f64::from(x), f64::from(y));
            }
            if saved_window.maximized {
                builder = builder.maximized(true);
            }
            #[cfg(target_os = "windows")]
            {
                builder = builder.decorations(false);
            }

            let window = builder.build()?;
            let win_app_handle = app.handle().clone();
            let win_clone = window.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { .. } = event {
                    if let Some(snapshot) = capture_window_state(&win_clone) {
                        let state = win_app_handle.state::<AppState>();
                        state::save_window_state(&state.app_data_dir, &snapshot);
                    }
                }
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building rs3code desktop shell");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<AppState>() {
                if let Ok(mut guard) = state.sidecar.lock() {
                    if let Some(mut sidecar) = guard.take() {
                        sidecar.shutdown();
                    }
                }
            }
        }
    });
}
