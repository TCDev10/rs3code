fn main() {
    // The UI is served from http://127.0.0.1:<port>, which Tauri treats as a
    // remote origin. Remote origins may only call app commands that have an
    // explicit permission, so declare them here and allow them in
    // capabilities/default.json.
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "get_client_settings",
            "set_client_settings",
            "pick_folder",
            "open_external",
            "reveal_window",
            "set_theme",
            "window_minimize",
            "window_toggle_maximize",
            "window_close",
            "window_is_maximized",
            "window_start_dragging",
        ])),
    )
    .expect("failed to run tauri-build");
}
