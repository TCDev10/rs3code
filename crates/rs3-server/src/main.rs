//! rs3code Rust server.
//!
//! Speaks the same desktop bootstrap, HTTP auth and Effect RPC WebSocket
//! protocol as the TypeScript server, so the existing web client and the
//! Tauri shell can talk to it unchanged.

mod assets;
mod auth;
mod bootstrap;
mod chat_projects;
#[path = "providers/claude.rs"]
mod claude;
mod claude_session;
mod cloud;
#[path = "providers/codex_app_server.rs"]
mod codex_app_server;
#[path = "providers/codex_catalog.rs"]
mod codex_catalog;
#[path = "providers/codex_projection.rs"]
mod codex_projection;
mod codex_session;
#[path = "providers/codex_store.rs"]
mod codex_store;
mod connect;
mod db;
mod devices;
mod diagnostics;
mod discovered;
mod dpop;
mod forge;
mod git_actions;
mod git_dispatch;
mod git_runtime;
mod git_worktrees;
mod guest_share;
mod home_widgets;
mod http;
mod http_auth;
mod integrations;
mod issues;
mod keybindings;
mod local_synthesis;
mod maintenance;
mod mcp_gateway;
mod mcp_oauth;
mod memories;
mod orchestration;
mod orchestration_attachments;
mod orchestration_checkpoints;
mod orchestration_commands;
mod orchestration_delegation;
mod orchestration_delivery;
mod orchestration_guest;
mod orchestration_http;
mod orchestration_lineage;
mod orchestration_native;
mod orchestration_palette;
mod orchestration_prepare;
mod orchestration_pull_watch;
mod orchestration_readable;
mod orchestration_recovery;
mod orchestration_runs;
mod orchestration_runtime;
mod orchestration_search;
mod orchestration_settlement;
mod orchestration_shell;
mod orchestration_terminal;
mod orchestration_title;
mod orchestration_wire;
mod orchestration_work;
mod orchestration_workspace;
mod peer_links;
mod preview;
mod project_clone;
mod prompt_suggestions;
mod providers;
mod pull_requests;
mod review;
mod rpc;
mod rpc_out;
mod scheduled_tasks;
mod secrets;
mod server_core;
mod settings;
mod source_control;
mod state;
mod terminal;
mod text_generation;
mod thread_handoff;
mod threads;
mod tools;
mod triage;
mod updates;
mod usage;
mod vcs;
mod voice;
mod workflows;
mod workspace_files;

use std::path::PathBuf;
use std::sync::Arc;

fn parse_bootstrap_fd() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--bootstrap-fd" {
            return args.next().and_then(|v| v.parse().ok());
        }
        if let Some(v) = arg.strip_prefix("--bootstrap-fd=") {
            return v.parse().ok();
        }
    }
    None
}

fn main() {
    let mut raw_args = std::env::args().skip(1);
    if raw_args.next().as_deref() == Some(local_synthesis::WORKER_ARG) {
        let kind = raw_args.next().unwrap_or_default();
        local_synthesis::run_worker_cli(&kind);
    }

    let bootstrap = match parse_bootstrap_fd() {
        Some(fd) => match bootstrap::read_bootstrap(fd) {
            Ok(b) => b,
            Err(err) => {
                eprintln!("[rs3-server] failed to read bootstrap envelope: {err}");
                std::process::exit(2);
            }
        },
        None => bootstrap::Bootstrap::from_env(),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    if let Err(err) = runtime.block_on(run(bootstrap)) {
        eprintln!("[rs3-server] fatal: {err}");
        std::process::exit(1);
    }
}

async fn run(bootstrap: bootstrap::Bootstrap) -> Result<(), String> {
    let t3_home = PathBuf::from(&bootstrap.t3_home);
    std::fs::create_dir_all(&t3_home)
        .map_err(|e| format!("cannot create t3Home {}: {e}", t3_home.display()))?;

    let db = db::Database::open(&t3_home)?;
    let auth = auth::Auth::load(&t3_home, bootstrap.desktop_bootstrap_token.clone())?;
    let settings = settings::SettingsStore::load(&t3_home)?;

    let static_dir = http::find_static_dir();
    eprintln!(
        "[rs3-server] starting on {}:{} (t3Home={}, static={})",
        bootstrap.host,
        bootstrap.port,
        t3_home.display(),
        static_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into())
    );

    let app_state = Arc::new(state::AppState::new(
        bootstrap.clone(),
        t3_home,
        db,
        auth,
        settings,
        static_dir,
    ));
    crate::server_core::publish_startup_lifecycle(&app_state);
    {
        let sampler = app_state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let _ = sampler.core.diagnostics.refresh();
            }
        });
    }
    crate::scheduled_tasks::start_scheduler(app_state.clone());
    crate::scheduled_tasks::recover_running(app_state.clone());

    let addr = format!("{}:{}", bootstrap.host, bootstrap.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("cannot bind {addr}: {e}"))?;
    eprintln!("[rs3-server] listening on http://{addr}");
    {
        let bound = listener.local_addr().ok();
        let host = bound
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|| bootstrap.host.clone());
        let port = bound.map(|a| a.port()).unwrap_or(bootstrap.port);
        crate::connect::restore_managed_connector_at_startup(&app_state, &host, port);
    }

    let router = http::router(app_state);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .map_err(|e| format!("server error: {e}"))
}
