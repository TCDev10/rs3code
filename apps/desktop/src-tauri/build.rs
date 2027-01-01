fn main() {
    // The UI is served from http://127.0.0.1:<port>, which Tauri treats as a
    // remote origin. Remote origins may only call app commands that have an
    // explicit permission, so declare them here and allow them in
    // capabilities/default.json.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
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
            "ssh_discover_hosts",
            "ssh_resolve_host",
            "ssh_ensure_tunnel",
            "ssh_release_tunnel",
            "ssh_disconnect_all",
            "snapshot_get_state",
            "snapshot_capture",
            "snapshot_list_pending",
            "snapshot_read",
            "snapshot_acknowledge",
            "update_get_state",
            "update_set_channel",
            "update_check",
            "update_download",
            "update_install",
            "preview_navigate",
            "preview_set_bounds",
            "preview_hide",
            "preview_close",
        ]),
    ))
    .expect("failed to run tauri-build");
}
