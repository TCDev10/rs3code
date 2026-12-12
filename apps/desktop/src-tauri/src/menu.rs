use std::sync::atomic::{AtomicU64, Ordering};
use tauri::menu::{Menu, MenuEvent, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager, Wry};

static ZOOM_PERCENT: AtomicU64 = AtomicU64::new(100);

pub fn build_app_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let settings_item = MenuItemBuilder::with_id("open-settings", "Settings...")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;

    let file_menu = SubmenuBuilder::new(app, "File")
        .item(&settings_item)
        .separator()
        .item(&PredefinedMenuItem::quit(app, Some("Quit"))?)
        .build()?;

    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .item(&PredefinedMenuItem::undo(app, None)?)
        .item(&PredefinedMenuItem::redo(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::cut(app, None)?)
        .item(&PredefinedMenuItem::copy(app, None)?)
        .item(&PredefinedMenuItem::paste(app, None)?)
        .item(&PredefinedMenuItem::select_all(app, None)?)
        .build()?;

    let reload_item = MenuItemBuilder::with_id("view-reload", "Reload")
        .accelerator("CmdOrCtrl+R")
        .build(app)?;
    let devtools_item = MenuItemBuilder::with_id("view-devtools", "Toggle Developer Tools")
        .accelerator("CmdOrCtrl+Shift+I")
        .build(app)?;
    let zoom_in_item = MenuItemBuilder::with_id("view-zoom-in", "Zoom In")
        .accelerator("CmdOrCtrl+=")
        .build(app)?;
    let zoom_out_item = MenuItemBuilder::with_id("view-zoom-out", "Zoom Out")
        .accelerator("CmdOrCtrl+-")
        .build(app)?;
    let zoom_reset_item = MenuItemBuilder::with_id("view-zoom-reset", "Reset Zoom")
        .accelerator("CmdOrCtrl+0")
        .build(app)?;

    let view_menu = SubmenuBuilder::new(app, "View")
        .item(&reload_item)
        .item(&devtools_item)
        .separator()
        .item(&zoom_in_item)
        .item(&zoom_out_item)
        .item(&zoom_reset_item)
        .build()?;

    let window_menu = SubmenuBuilder::new(app, "Window")
        .item(&PredefinedMenuItem::minimize(app, None)?)
        .item(&PredefinedMenuItem::close_window(app, None)?)
        .build()?;

    Menu::with_items(app, &[&file_menu, &edit_menu, &view_menu, &window_menu])
}

pub fn handle_menu_event(app: &AppHandle, event: MenuEvent) {
    let id = event.id().as_ref();
    let Some(webview) = app.get_webview_window("main") else {
        return;
    };

    match id {
        "open-settings" => {
            let _ = app.emit("menu-action", "open-settings");
        }
        "view-reload" => {
            let _ = webview.eval("window.location.reload()");
        }
        "view-devtools" => {
            if webview.is_devtools_open() {
                webview.close_devtools();
            } else {
                webview.open_devtools();
            }
        }
        "view-zoom-in" => {
            let next = (ZOOM_PERCENT.load(Ordering::Relaxed) + 10).min(200);
            ZOOM_PERCENT.store(next, Ordering::Relaxed);
            let _ = webview.set_zoom(next as f64 / 100.0);
        }
        "view-zoom-out" => {
            let current = ZOOM_PERCENT.load(Ordering::Relaxed);
            let next = current.saturating_sub(10).max(50);
            ZOOM_PERCENT.store(next, Ordering::Relaxed);
            let _ = webview.set_zoom(next as f64 / 100.0);
        }
        "view-zoom-reset" => {
            ZOOM_PERCENT.store(100, Ordering::Relaxed);
            let _ = webview.set_zoom(1.0);
        }
        _ => {}
    }
}
