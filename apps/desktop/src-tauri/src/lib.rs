mod bridge;
#[cfg(target_os = "macos")]
mod menu;
mod preview;
mod sidecar;
mod snapshot;
mod ssh;
mod state;
mod updater;

use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::webview::NewWindowResponse;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, Theme, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

struct AppState {
    app_data_dir: PathBuf,
    sidecar: Mutex<Option<sidecar::SidecarState>>,
    ssh_tunnels: Mutex<ssh::SshTunnelManager>,
    updater: Mutex<updater::UpdateManager>,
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

#[tauri::command]
fn ssh_discover_hosts() -> Vec<ssh::SshHostEntry> {
    ssh::discover_hosts()
}

#[tauri::command]
fn ssh_resolve_host(host: String) -> Result<Value, String> {
    ssh::resolve_host(&host)
}

#[tauri::command]
fn ssh_ensure_tunnel(
    state: tauri::State<'_, AppState>,
    host: String,
    remote_port: u16,
) -> Result<Value, String> {
    let mut mgr = state
        .ssh_tunnels
        .lock()
        .map_err(|_| "SSH tunnel manager lock poisoned".to_string())?;
    mgr.ensure_tunnel(&host, remote_port)
}

#[tauri::command]
fn ssh_release_tunnel(state: tauri::State<'_, AppState>, id: String) {
    if let Ok(mut mgr) = state.ssh_tunnels.lock() {
        mgr.release_tunnel(&id);
    }
}

#[tauri::command]
fn ssh_disconnect_all(state: tauri::State<'_, AppState>) {
    if let Ok(mut mgr) = state.ssh_tunnels.lock() {
        mgr.shutdown_all();
    }
}

#[tauri::command]
fn snapshot_get_state() -> Value {
    snapshot::get_state()
}

#[tauri::command]
fn snapshot_capture(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    snapshot::capture_screen(&state.app_data_dir)
}

#[tauri::command]
fn snapshot_list_pending(state: tauri::State<'_, AppState>) -> Vec<Value> {
    snapshot::list_pending(&state.app_data_dir)
}

#[tauri::command]
fn snapshot_read(state: tauri::State<'_, AppState>, id: String) -> Result<Value, String> {
    snapshot::read_snapshot(&state.app_data_dir, &id)
}

#[tauri::command]
fn snapshot_acknowledge(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    snapshot::acknowledge_snapshot(&state.app_data_dir, &id)
}

fn current_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        "other"
    }
}

#[tauri::command]
fn update_get_state(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let version = app.package_info().version.to_string();
    state
        .updater
        .lock()
        .map(|u| u.state_json(&version, current_arch()))
        .unwrap_or_else(|_| serde_json::json!({ "enabled": false, "status": "error" }))
}

#[tauri::command]
fn update_set_channel(app: AppHandle, state: tauri::State<'_, AppState>, channel: String) -> Value {
    let version = app.package_info().version.to_string();
    if let Ok(mut u) = state.updater.lock() {
        u.set_channel(&channel);
        let next = u.state_json(&version, current_arch());
        let _ = app.emit("update-state", &next);
        return next;
    }
    serde_json::json!({ "enabled": false, "status": "error" })
}

#[tauri::command]
fn update_check(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let version = app.package_info().version.to_string();
    if let Ok(mut u) = state.updater.lock() {
        let checked = u.check_for_update(&version);
        let next = u.state_json(&version, current_arch());
        let _ = app.emit("update-state", &next);
        return serde_json::json!({
            "checked": checked,
            "state": next,
        });
    }
    serde_json::json!({ "checked": false, "state": { "enabled": false, "status": "error" } })
}

#[tauri::command]
fn update_download(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let version = app.package_info().version.to_string();
    let mut u = state
        .updater
        .lock()
        .map_err(|_| "Updater lock poisoned".to_string())?;
    let accepted = u.download_update(&state.app_data_dir)?;
    let next = u.state_json(&version, current_arch());
    let _ = app.emit("update-state", &next);
    Ok(serde_json::json!({
        "accepted": accepted,
        "state": next,
    }))
}

#[tauri::command]
fn update_install(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let version = app.package_info().version.to_string();
    let mut u = state
        .updater
        .lock()
        .map_err(|_| "Updater lock poisoned".to_string())?;
    let accepted = u.install_update()?;
    let next = u.state_json(&version, current_arch());
    let _ = app.emit("update-state", &next);
    Ok(serde_json::json!({
        "accepted": accepted,
        "state": next,
    }))
}

#[tauri::command]
fn preview_navigate(app: AppHandle, url: String) -> Result<(), String> {
    preview::navigate(&app, &url)
}

#[tauri::command]
fn preview_set_bounds(app: AppHandle, bounds: preview::PreviewBounds) -> Result<(), String> {
    preview::set_bounds(&app, bounds)
}

#[tauri::command]
fn preview_hide(app: AppHandle) {
    preview::hide(&app);
}

#[tauri::command]
fn preview_close(app: AppHandle) {
    preview::close(&app);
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
            ssh_discover_hosts,
            ssh_resolve_host,
            ssh_ensure_tunnel,
            ssh_release_tunnel,
            ssh_disconnect_all,
            snapshot_get_state,
            snapshot_capture,
            snapshot_list_pending,
            snapshot_read,
            snapshot_acknowledge,
            update_get_state,
            update_set_channel,
            update_check,
            update_download,
            update_install,
            preview_navigate,
            preview_set_bounds,
            preview_hide,
            preview_close,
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
                ssh_tunnels: Mutex::new(ssh::SshTunnelManager::default()),
                updater: Mutex::new(updater::UpdateManager::default()),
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
                if let Ok(mut ssh_mgr) = state.ssh_tunnels.lock() {
                    ssh_mgr.shutdown_all();
                }
                if let Ok(mut guard) = state.sidecar.lock() {
                    if let Some(mut sidecar) = guard.take() {
                        sidecar.shutdown();
                    }
                }
            }
        }
    });
}
