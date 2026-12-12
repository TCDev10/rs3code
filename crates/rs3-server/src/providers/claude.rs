#[path = "claude/auth.rs"]
mod auth;
#[path = "claude/process.rs"]
mod process;
#[path = "claude/status.rs"]
mod status;
#[path = "claude/turn.rs"]
mod turn;

pub(crate) use auth::ticket_owner;
pub(crate) use status::{config_stream, refresh_rpc};
pub(crate) use turn::{command, start_turn};

use crate::state::AppState;
use process::{string, Instance};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

pub(crate) struct Claude {
    turns: Mutex<HashMap<String, turn::ActiveTurn>>,
    auth: auth::AuthFlows,
    snapshots: Mutex<HashMap<String, status::Snapshot>>,
    provider_changes: broadcast::Sender<()>,
    initial_probe: std::sync::atomic::AtomicBool,
}

impl Claude {
    pub fn new() -> Self {
        Self {
            turns: Mutex::default(),
            auth: auth::AuthFlows::new(),
            snapshots: Mutex::default(),
            provider_changes: broadcast::channel(32).0,
            initial_probe: false.into(),
        }
    }

    pub fn merge_config(&self, config: &mut Value) {
        status::merge_config(self, config);
    }

    pub fn ensure_probed(state: &Arc<AppState>) {
        if !state
            .claude
            .initial_probe
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            let mut changes = state.settings.changes.subscribe();
            let state = Arc::downgrade(state);
            tokio::spawn(async move {
                let mut previous = None;
                loop {
                    let Some(state) = state.upgrade() else { break };
                    let instances = Instance::all(&state.settings.current());
                    if previous.as_ref() != Some(&instances) {
                        status::refresh(&state, &Value::Null).await;
                        previous = Some(instances);
                    }
                    drop(state);
                    if matches!(
                        changes.recv().await,
                        Err(broadcast::error::RecvError::Closed)
                    ) {
                        break;
                    }
                }
            });
        }
    }
}

pub(crate) fn runtime_mode_limits(state: &AppState, payload: &Value) -> Value {
    let limit = string(payload, "instanceId")
        .and_then(|id| Instance::from_settings(&state.settings.current(), id))
        .filter(|instance| instance.enabled)
        .and_then(|instance| instance.auto_limit(Path::new(string(payload, "cwd")?)));
    json!({"limits": limit.map(|reason| json!({"mode":"auto","reason":reason})).into_iter().collect::<Vec<_>>()})
}

pub(crate) use auth::rpc as auth_rpc;
