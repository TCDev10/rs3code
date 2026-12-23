//! Shared git/source-control runtime: file watching, clone and worktree-setup trackers.

use crate::state::AppState;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

pub struct GitRuntime {
    pub clone_changes: broadcast::Sender<Value>,
    pub setup_changes: broadcast::Sender<(String, Value)>,
    pub clones: Mutex<HashMap<String, crate::project_clone::TrackedClone>>,
    pub setups: Mutex<HashMap<String, crate::git_worktrees::TrackedSetup>>,
    pub sign_ins: Mutex<HashMap<String, crate::source_control::PendingSignIn>>,
    watched: Mutex<HashSet<String>>,
    watchers: Mutex<Vec<RecommendedWatcher>>,
}

impl GitRuntime {
    pub fn new() -> Self {
        Self {
            clone_changes: broadcast::channel(64).0,
            setup_changes: broadcast::channel(64).0,
            clones: Mutex::new(HashMap::new()),
            setups: Mutex::new(HashMap::new()),
            sign_ins: Mutex::new(HashMap::new()),
            watched: Mutex::new(HashSet::new()),
            watchers: Mutex::new(Vec::new()),
        }
    }

    pub fn ensure_watch(&self, cwd: &str, refresh: broadcast::Sender<()>) {
        let mut watched = self.watched.lock().unwrap();
        if !watched.insert(cwd.to_string()) {
            return;
        }
        drop(watched);
        let cwd_owned = cwd.to_string();
        let refresh_watch = refresh.clone();
        let mut paths = vec![std::path::PathBuf::from(cwd)];
        if let Some(git_dir) = crate::vcs::git_dir(cwd) {
            paths.push(git_dir);
        }
        match notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
            if res.is_ok() {
                let _ = refresh_watch.send(());
            }
        }) {
            Ok(mut watcher) => {
                for path in &paths {
                    if path.exists() {
                        let _ = watcher.watch(path, RecursiveMode::Recursive);
                    }
                }
                self.watchers.lock().unwrap().push(watcher);
            }
            Err(err) => {
                eprintln!("[rs3-server] git watch failed for {cwd_owned}: {err}");
            }
        }
        // Polling covers missed events and repositories created after the first subscribe.
        tokio::spawn(async move {
            let mut last = stamp(&cwd_owned);
            loop {
                tokio::time::sleep(Duration::from_millis(750)).await;
                let next = stamp(&cwd_owned);
                if next != last {
                    last = next;
                    let _ = refresh.send(());
                }
            }
        });
    }
}

fn stamp(cwd: &str) -> String {
    let mut parts = Vec::new();
    if let Some(git_dir) = crate::vcs::git_dir(cwd) {
        for name in ["HEAD", "index", "ORIG_HEAD"] {
            let path = git_dir.join(name);
            if let Ok(meta) = std::fs::metadata(&path) {
                parts.push(format!("{name}:{:?}", meta.modified().ok()));
            }
        }
    }
    parts.push(crate::vcs::branch(cwd).to_string());
    parts.join("|")
}

pub fn watch_cwd(state: &Arc<AppState>, cwd: &str) {
    state.git.ensure_watch(cwd, state.vcs_refresh.clone());
}
