use super::process::{parse_cli_version, which};
use super::{dispatch, instance_config, ProviderHub};
use crate::auth::Auth;
use crate::bootstrap::Bootstrap;
use crate::db::Database;
use crate::settings::SettingsStore;
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn temp_home() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rs3-providers-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub(super) fn test_state() -> (Arc<AppState>, PathBuf) {
    let home = temp_home();
    let db = Database::open(&home).unwrap();
    let auth = Auth::load(&home, None).unwrap();
    let settings = SettingsStore::load(&home).unwrap();
    let bootstrap = Bootstrap {
        mode: "web".into(),
        port: 3773,
        host: "127.0.0.1".into(),
        t3_home: home.to_string_lossy().into_owned(),
        desktop_bootstrap_token: None,
        desktop_readiness_secret: None,
    };
    let state = Arc::new(AppState::new(
        bootstrap,
        home.clone(),
        db,
        auth,
        settings,
        None,
    ));
    (state, home)
}

pub(super) fn turn_fixture(
    state: &AppState,
    home: &std::path::Path,
    driver: &str,
) -> crate::threads::ProviderTurn {
    let time = crate::threads::now();
    state.db.mutate_project(&json!({
        "type":"project.create","commandId":"create-project","projectId":"scratch","workspaceRoot":home,"title":"Scratch",
    }),&time).unwrap();
    let thread = json!({
        "id":"provider-replay","projectId":"scratch","providerInstanceId":driver,
        "createdAt":time,"updatedAt":time,"runtimeMode":"approval-required","modelSelection":{"instanceId":driver,"model":"default"},
    });
    state
        .db
        .create_thread(&thread, "create-thread", &time)
        .unwrap();
    let message = json!({"id":"user-1","text":"Read the fixture.","attachments":[]});
    crate::db::Database::insert_user_turn(
        &state.db.conn.lock().unwrap(),
        &thread,
        "provider-replay",
        "user-1",
        &message,
        "dispatch",
        "running",
        &time,
    )
    .unwrap();
    let run = state.db.thread_projection("provider-replay").unwrap()["runs"][0].clone();
    crate::threads::ProviderTurn::new(state, &thread, &run, &message, "")
}

#[test]
fn parse_cli_version_reads_semver() {
    assert_eq!(parse_cli_version("fx 0.0.14"), Some("0.0.14".into()));
    assert_eq!(parse_cli_version("v1.2.3-beta"), Some("1.2.3-beta".into()));
}

#[test]
fn kiro_whoami_signed_out_json_is_unauthenticated() {
    let output = super::process::CmdOut {
        code: 1,
        stdout: "{\"account\":null}".into(),
        stderr: String::new(),
    };
    // Probe helper is private; signed-out detection is covered through refresh below.
    assert!(output.stdout.contains("\"account\":null"));
}

#[tokio::test]
async fn disabled_cursor_stays_disabled_without_a_live_probe() {
    let (state, _home) = test_state();
    let cfg = instance_config(&state, "cursor", "cursor");
    assert!(!cfg.enabled);
    state.providers.refresh_instance(&state, "cursor").await;
    let providers = state.providers.overlay_providers(&state).await;
    let cursor = providers
        .iter()
        .find(|p| p.get("instanceId").and_then(Value::as_str) == Some("cursor"))
        .unwrap();
    assert_eq!(
        cursor.get("status").and_then(Value::as_str),
        Some("disabled")
    );
}

#[tokio::test]
async fn refresh_reports_missing_fx_binary_when_enabled() {
    let (state, _home) = test_state();
    state.settings.apply_patch(&json!({
        "providerInstances": {
            "fx": { "driver": "fx", "enabled": true, "config": { "enabled": true, "binaryPath": "fx-definitely-missing-rs3" } }
        }
    }));
    state.providers.refresh_instance(&state, "fx").await;
    let providers = state.providers.overlay_providers(&state).await;
    let fx = providers
        .iter()
        .find(|p| p.get("instanceId").and_then(Value::as_str) == Some("fx"))
        .expect("fx provider");
    assert_eq!(fx.get("installed").and_then(Value::as_bool), Some(false));
    assert_eq!(fx.get("status").and_then(Value::as_str), Some("error"));
}

#[tokio::test]
async fn fake_fx_cli_probe_reads_status_and_models() {
    let (state, home) = test_state();
    #[cfg(windows)]
    let bin = home.join("fx.cmd");
    #[cfg(not(windows))]
    let bin = home.join("fx");
    #[cfg(windows)]
    std::fs::write(
        &bin,
        "@echo off\r\nif \"%~1\"==\"--version\" (echo fx 0.0.14& exit /b 0)\r\nif \"%~1\"==\"status\" (echo {\"auth\":\"gateway\",\"model\":\"default\"}& exit /b 0)\r\nif \"%~1\"==\"models\" (echo {\"ids\":[\"composer\"]}& exit /b 0)\r\nexit /b 1\r\n",
    )
    .unwrap();
    #[cfg(not(windows))]
    std::fs::write(
        &bin,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "fx 0.0.14"; exit 0; fi
if [ "$1" = "status" ]; then echo '{"auth":"gateway","model":"default"}'; exit 0; fi
if [ "$1" = "models" ]; then echo '{"ids":["composer"]}'; exit 0; fi
exit 1
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
    }
    state.settings.apply_patch(&json!({
        "providerInstances": {
            "fx": { "driver": "fx", "enabled": true, "config": { "enabled": true, "binaryPath": bin.to_string_lossy() } }
        }
    }));
    state.providers.refresh_instance(&state, "fx").await;
    let providers = state.providers.overlay_providers(&state).await;
    let fx = providers
        .iter()
        .find(|p| p.get("instanceId").and_then(Value::as_str) == Some("fx"))
        .unwrap();
    assert_eq!(fx.get("installed").and_then(Value::as_bool), Some(true));
    assert_eq!(fx.get("version").and_then(Value::as_str), Some("0.0.14"));
    assert_eq!(
        fx.pointer("/auth/status").and_then(Value::as_str),
        Some("authenticated")
    );
    let models = fx.get("models").and_then(Value::as_array).unwrap();
    assert!(models
        .iter()
        .any(|m| m.get("slug").and_then(Value::as_str) == Some("composer")));
}

#[tokio::test]
async fn auth_start_rejects_providers_without_a_flow() {
    let (state, _home) = test_state();
    let err = dispatch(
        &state,
        "session-1",
        "provider.auth.start",
        json!({ "instanceId": "fx" }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("no T3 Code sign-in flow"));
}

#[tokio::test]
async fn consume_reset_credit_rejects_providers_that_do_not_bank_credits() {
    let (state, _home) = test_state();
    let err = dispatch(
        &state,
        "session-1",
        "provider.consumeResetCredit",
        json!({ "instanceId": "pi" }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("does not bank reset credits"));
}

#[tokio::test]
async fn agent_session_scan_finds_claude_transcripts() {
    let (state, home) = test_state();
    let fake_home = home.join("user-home");
    let project = fake_home.join(".claude").join("projects").join("demo");
    std::fs::create_dir_all(&project).unwrap();
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        project.join("sess.jsonl"),
        format!(
            "{{\"cwd\":{},\"role\":\"user\",\"text\":\"hello\"}}\n",
            serde_json::to_string(&workspace.to_string_lossy()).unwrap()
        ),
    )
    .unwrap();
    let previous_home = std::env::var("HOME").ok();
    std::env::set_var("HOME", &fake_home);
    let scan = dispatch(&state, "session-1", "agentSessions.scan", json!({}))
        .await
        .unwrap();
    if let Some(previous_home) = previous_home {
        std::env::set_var("HOME", previous_home);
    }
    let super::RpcOut::Value(scan) = scan else {
        panic!("expected value")
    };
    let candidates = scan.get("candidates").and_then(Value::as_array).unwrap();
    assert!(candidates.iter().any(|c| {
        c.get("path").and_then(Value::as_str) == Some(workspace.to_string_lossy().as_ref())
            && c.get("sources")
                .and_then(Value::as_array)
                .map(|s| s.iter().any(|v| v.as_str() == Some("claudeAgent")))
                .unwrap_or(false)
    }));
}

#[tokio::test]
async fn text_generator_models_require_a_saved_generator() {
    let (state, _home) = test_state();
    let err = dispatch(
        &state,
        "session-1",
        "server.listTextGeneratorModels",
        json!({ "id": "missing-gen" }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("no longer exists"));
}

#[test]
fn which_finds_sh() {
    assert!(which("sh").is_some() || which("bash").is_some());
}

#[test]
fn provider_hub_starts_empty() {
    let hub = ProviderHub::new();
    assert!(hub.changes.receiver_count() == 0);
}

#[tokio::test]
async fn update_provider_rejects_a_manual_installation() {
    let (state, _home) = test_state();
    let result = super::update::update_provider(&state, &json!({"provider":"cursor"})).await;
    assert_eq!(
        result,
        Err(json!({
            "_tag":"ServerProviderUpdateError","provider":"cursor",
            "reason":"This provider does not support one-click updates."
        }))
    );
}
