//! RPC dispatch for git, VCS, worktrees, source control and project clones.

use crate::rpc_out::{chunk, defect, success, Out, ReqId};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

pub fn is_git_method(method: &str) -> bool {
    matches!(
        method,
        "server.discoverSourceControl"
            | "sourceControl.lookupRepository"
            | "sourceControl.cloneRepository"
            | "sourceControl.publishRepository"
            | "sourceControl.signInStart"
            | "sourceControl.signInWait"
            | "sourceControl.signInCancel"
            | "sourceControl.appAccess"
            | "sourceControl.starred"
            | "sourceControl.star"
            | "projectClone.start"
            | "projectClone.cancel"
            | "projectClone.retry"
            | "subscribeProjectClones"
            | "subscribeVcsStatus"
            | "subscribeVcsBranch"
            | "vcs.refreshStatus"
            | "vcs.refreshBranch"
            | "vcs.pull"
            | "vcs.listRefs"
            | "vcs.createRef"
            | "vcs.switchRef"
            | "vcs.init"
            | "vcs.createWorktree"
            | "vcs.removeWorktree"
            | "subscribeWorktreeSetup"
            | "worktreeSetup.cancel"
            | "git.runStackedAction"
            | "git.resolvePullRequest"
            | "git.preparePullRequestThread"
    )
}

fn reply_ok(tx: &mpsc::UnboundedSender<Out>, id: &ReqId, value: Value) {
    let _ = tx.send(success(id, value));
}

fn reply_err(tx: &mpsc::UnboundedSender<Out>, id: &ReqId, message: String) {
    let _ = tx.send(defect(id, message));
}

pub fn handle(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    method: &str,
    payload: Value,
) {
    match method {
        "server.discoverSourceControl" => reply_ok(tx, &id, crate::source_control::discover()),
        "sourceControl.lookupRepository" => {
            match crate::source_control::lookup_repository(&payload) {
                Ok(v) => reply_ok(tx, &id, v),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "sourceControl.cloneRepository" => {
            match crate::source_control::clone_repository(&payload) {
                Ok(v) => reply_ok(tx, &id, v),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "sourceControl.publishRepository" => {
            match crate::source_control::publish_repository(&payload) {
                Ok(v) => reply_ok(tx, &id, v),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "sourceControl.signInStart" => {
            match crate::source_control::sign_in_start(state, &payload) {
                Ok(v) => reply_ok(tx, &id, v),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "sourceControl.signInWait" => {
            let state2 = state.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            tokio::spawn(async move {
                match crate::source_control::sign_in_wait(&state2, &payload).await {
                    Ok(v) => {
                        let _ = tx2.send(success(&id2, v));
                    }
                    Err(e) => {
                        let _ = tx2.send(defect(&id2, e));
                    }
                }
            });
        }
        "sourceControl.signInCancel" => {
            match crate::source_control::sign_in_cancel(state, &payload) {
                Ok(v) => reply_ok(tx, &id, v),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "sourceControl.appAccess" => reply_ok(tx, &id, crate::source_control::app_access(&payload)),
        "sourceControl.starred" => {
            reply_ok(tx, &id, json!(crate::source_control::starred(&payload)))
        }
        "sourceControl.star" => reply_ok(tx, &id, json!(crate::source_control::star(&payload))),
        "projectClone.start" => match crate::project_clone::start(state, &payload) {
            Ok(v) => reply_ok(tx, &id, v),
            Err(e) => reply_err(tx, &id, e),
        },
        "projectClone.cancel" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
            reply_ok(
                tx,
                &id,
                json!({ "applied": crate::project_clone::cancel(state, project_id) }),
            );
        }
        "projectClone.retry" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
            match crate::project_clone::retry(state, project_id) {
                Ok(applied) => reply_ok(tx, &id, json!({ "applied": applied })),
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "subscribeProjectClones" => {
            let _ = tx.send(chunk(&id, vec![crate::project_clone::snapshots(state)]));
            let mut changes = state.git.clone_changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match changes.recv().await {
                            Ok(list) => {
                                if tx2.send(chunk(&id2, vec![list])).is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "subscribeVcsStatus" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string();
            let omit = payload
                .get("omitWorkingTreeFiles")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::git_runtime::watch_cwd(state, &cwd);
            let (local, remote) = crate::vcs::enrich_status(&cwd, omit);
            let _ = tx.send(chunk(
                &id,
                vec![json!({ "_tag": "snapshot", "local": local, "remote": remote })],
            ));
            let mut refresh_rx = state.vcs_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    let mut last = (local, remote);
                    loop {
                        match refresh_rx.recv().await {
                            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let next = crate::vcs::enrich_status(&cwd, omit);
                                if next != last {
                                    let _ = tx2.send(chunk(
                                        &id2,
                                        vec![json!({ "_tag": "localUpdated", "local": next.0 })],
                                    ));
                                    let _ = tx2.send(chunk(
                                        &id2,
                                        vec![json!({ "_tag": "remoteUpdated", "remote": next.1 })],
                                    ));
                                    last = next;
                                }
                            }
                            Err(_) => break,
                        }
                        if tx2.is_closed() {
                            break;
                        }
                    }
                }),
            );
        }
        "subscribeVcsBranch" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string();
            crate::git_runtime::watch_cwd(state, &cwd);
            let _ = tx.send(chunk(&id, vec![crate::vcs::branch(&cwd)]));
            let mut refresh_rx = state.vcs_refresh.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    let mut last = crate::vcs::branch(&cwd);
                    loop {
                        match refresh_rx.recv().await {
                            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let next = crate::vcs::branch(&cwd);
                                if next != last {
                                    if tx2.send(chunk(&id2, vec![next.clone()])).is_err() {
                                        break;
                                    }
                                    last = next;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "vcs.refreshStatus" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".");
            crate::git_runtime::watch_cwd(state, cwd);
            let _ = state.vcs_refresh.send(());
            reply_ok(
                tx,
                &id,
                crate::vcs::refresh_status_result(
                    cwd,
                    payload.get("omitResult").and_then(Value::as_bool) == Some(true),
                ),
            );
        }
        "vcs.refreshBranch" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".");
            crate::git_runtime::watch_cwd(state, cwd);
            let _ = state.vcs_refresh.send(());
            reply_ok(tx, &id, Value::Null);
        }
        "vcs.pull" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            match crate::vcs::pull(cwd) {
                Ok(v) => {
                    let _ = state.vcs_refresh.send(());
                    reply_ok(tx, &id, v);
                }
                Err(e) => reply_err(tx, &id, e),
            }
        }
        "vcs.listRefs" => match crate::vcs::list_refs(&payload) {
            Ok(v) => reply_ok(tx, &id, v),
            Err(e) => reply_err(tx, &id, e),
        },
        "vcs.createRef" => match crate::vcs::create_ref(&payload) {
            Ok(v) => {
                let _ = state.vcs_refresh.send(());
                reply_ok(tx, &id, v);
            }
            Err(e) => reply_err(tx, &id, e),
        },
        "vcs.switchRef" => match crate::vcs::switch_ref(&payload) {
            Ok(v) => {
                let _ = state.vcs_refresh.send(());
                reply_ok(tx, &id, v);
            }
            Err(e) => reply_err(tx, &id, e),
        },
        "vcs.init" => match crate::vcs::init_repo(&payload) {
            Ok(v) => {
                let _ = state.vcs_refresh.send(());
                reply_ok(tx, &id, v);
            }
            Err(e) => reply_err(tx, &id, e),
        },
        "vcs.createWorktree" => match crate::git_worktrees::create_worktree(state, &payload) {
            Ok(v) => {
                let _ = state.vcs_refresh.send(());
                reply_ok(tx, &id, v);
            }
            Err(e) => reply_err(tx, &id, e),
        },
        "vcs.removeWorktree" => match crate::git_worktrees::remove_worktree(&payload) {
            Ok(v) => {
                let _ = state.vcs_refresh.send(());
                reply_ok(tx, &id, v);
            }
            Err(e) => reply_err(tx, &id, e),
        },
        "subscribeWorktreeSetup" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let _ = tx.send(chunk(
                &id,
                vec![crate::git_worktrees::setup_snapshot(state, &thread_id)],
            ));
            let mut changes = state.git.setup_changes.subscribe();
            let tx2 = tx.clone();
            let id2 = id.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    loop {
                        match changes.recv().await {
                            Ok((tid, snapshot)) if tid == thread_id => {
                                if tx2.send(chunk(&id2, vec![snapshot])).is_err() {
                                    break;
                                }
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => break,
                        }
                    }
                }),
            );
        }
        "worktreeSetup.cancel" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            reply_ok(
                tx,
                &id,
                json!({ "cancelled": crate::git_worktrees::cancel_setup(state, thread_id) }),
            );
        }
        "git.runStackedAction" => {
            let tx2 = tx.clone();
            let id2 = id.clone();
            let state2 = state.clone();
            streams.insert(
                id,
                tokio::spawn(async move {
                    let (events, result) =
                        crate::git_actions::run_stacked_action(Some(&state2), &payload).await;
                    for event in events {
                        if tx2.send(chunk(&id2, vec![event])).is_err() {
                            return;
                        }
                    }
                    let _ = state2.vcs_refresh.send(());
                    match result {
                        Ok(_) => {
                            let _ = tx2.send(success(&id2, Value::Null));
                        }
                        Err(e) => {
                            let _ = tx2.send(defect(&id2, e));
                        }
                    }
                }),
            );
        }
        "git.resolvePullRequest" => match crate::git_actions::resolve_pull_request(&payload) {
            Ok(v) => reply_ok(tx, &id, v),
            Err(e) => reply_err(tx, &id, e),
        },
        "git.preparePullRequestThread" => {
            match crate::git_actions::prepare_pull_request_thread(state, &payload) {
                Ok(v) => {
                    let _ = state.vcs_refresh.send(());
                    reply_ok(tx, &id, v);
                }
                Err(e) => reply_err(tx, &id, e),
            }
        }
        _ => {}
    }
}
