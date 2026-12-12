use crate::db::Database;
use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use tokio::sync::oneshot;

const LABEL: &str = "Preparing workspace";

pub(crate) fn item(
    conn: &Connection,
    run: &Value,
    status: &str,
    phase: Option<&str>,
    time: &str,
    command: &str,
) -> Result<i64, String> {
    let run_id = required(run, "id")?;
    let thread = required(run, "threadId")?;
    let id = format!("turn-item:rs3:prepare:{run_id}");
    let existing: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let mut row = if let Some(raw) = &existing {
        serde_json::from_str(raw).map_err(|error| error.to_string())?
    } else {
        json!({"id":id,"threadId":thread,"runId":run_id,"nodeId":run["rootNodeId"],
            "ordinal":Database::next_turn_ordinal(conn,thread),"type":"command_execution","input":LABEL,
            "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"startedAt":time})
    };
    row["title"] = json!(match phase {
        Some("worktree") => "Preparing worktree",
        Some("setup") => "Starting setup script",
        _ => LABEL,
    });
    row["status"] = json!(status);
    row["updatedAt"] = json!(time);
    row["completedAt"] = json!((status != "running").then_some(time));
    if existing.is_some() {
        conn.execute(
            "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE turn_item_id=?1",
            params![id,status,time,row.to_string()],
        ).map_err(|error| error.to_string())?;
    } else {
        crate::orchestration_runtime::add_item(conn, &row)?;
    }
    Database::append_thread_event(conn, thread, "turn-item.updated", command, time, &row)
        .map_err(|error| error.to_string())
}

fn script<'a>(settings: &'a Value, project: &'a Value) -> Option<&'a Value> {
    let id = project["id"].as_str()?;
    let project_scripts = &project["scripts"];
    let defaults = &settings["defaultProjectScripts"];
    let scripts = settings["projectSettingsOverrides"][id]
        .get("defaultProjectScripts")
        .or_else(|| {
            if settings["projectSettingsFolded"] == true {
                Some(defaults)
            } else {
                None
            }
        })
        .or_else(|| {
            settings["projectScriptOverrides"].get(id).map(|local| {
                if local.is_null() {
                    defaults
                } else {
                    local
                }
            })
        })
        .unwrap_or_else(|| {
            if project_scripts
                .as_array()
                .is_some_and(|scripts| !scripts.is_empty())
            {
                project_scripts
            } else {
                defaults
            }
        });
    scripts
        .as_array()?
        .iter()
        .find(|script| script["runOnWorktreeCreate"] == true)
}

fn record_workspace(
    state: &AppState,
    thread: &str,
    run: &str,
    ticket: &str,
    workspace: &crate::orchestration_workspace::Workspace,
) -> Result<(), String> {
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let changed = tx.execute(
        "UPDATE orchestration_v2_projection_runs
          SET payload_json=json_set(payload_json,'$.rs3PreparationStage',
            CASE WHEN json_extract(payload_json,'$.rs3PreparationStage')='ready' THEN 'ready' ELSE 'workspace' END)
          WHERE thread_id=?1 AND run_id=?2 AND status='preparing'
            AND COALESCE(json_extract(payload_json,'$.rs3PreparationAttempt'),run_id)=?3",
        params![thread,run,ticket],
    ).map_err(|error|error.to_string())?;
    if changed == 0 {
        return Err("Workspace preparation ended".into());
    }
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET
          payload_json=json_set(payload_json,'$.branch',json(?2),'$.worktreePath',json(?3),'$.rs3TrackedWorktrees',json(?4))
          WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
        params![thread,workspace.branch.to_string(),workspace.path.to_string(),json!(workspace.tracked).to_string()],
    ).map_err(|error|error.to_string()).and_then(|changed|
        if changed == 1 { Ok(()) } else { Err("Thread is unavailable".into()) })?;
    tx.commit().map_err(|error| error.to_string())
}

fn stage(
    state: &AppState,
    thread: &str,
    run: &str,
    ticket: &str,
    stage: &str,
) -> Result<(), String> {
    let conn = state.db.conn.lock().unwrap();
    let changed = conn.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.rs3PreparationStage',?4)
          WHERE thread_id=?1 AND run_id=?2 AND status='preparing'
            AND COALESCE(json_extract(payload_json,'$.rs3PreparationAttempt'),run_id)=?3",
        params![thread,run,ticket,stage],
    ).map_err(|error|error.to_string())?;
    if changed == 1 {
        Ok(())
    } else {
        Err("Workspace preparation ended".into())
    }
}

async fn run_command(
    project: &Value,
    path: &str,
    command: &str,
    stop: &mut oneshot::Receiver<()>,
) -> Result<(), String> {
    let shell = if cfg!(windows) {
        "powershell.exe"
    } else {
        "/bin/sh"
    };
    let mut child = tokio::process::Command::new(shell);
    if cfg!(windows) {
        child.args(["-NoProfile", "-NonInteractive", "-Command", command]);
    } else {
        child.args(["-c", command]);
    }
    child
        .current_dir(path)
        .env("T3CODE_PROJECT_ROOT", required(project, "workspaceRoot")?)
        .env("T3CODE_WORKTREE_PATH", path)
        .env("COLORTERM", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    child.process_group(0);
    let mut child = child
        .spawn()
        .map_err(|_| "Could not start the project setup script")?;
    let tree = crate::threads::TurnProcessTree::attach(&child)
        .map_err(|_| "Could not manage the setup script process")?;
    let result = tokio::select! {
        result = child.wait() => match result {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("Project setup script failed (exit code {})",status.code().unwrap_or(-1))),
            Err(_) => Err("Could not read the setup script exit status".into()),
        },
        _ = stop => Err("Workspace preparation was stopped".into()),
    };
    drop(tree);
    result
}

fn command(
    state: &Arc<AppState>,
    thread: &str,
    run: &str,
    ticket: &str,
    kind: &str,
    fields: Value,
) -> Result<i64, String> {
    let mut input = fields;
    input["type"] = json!(kind);
    input["commandId"] = json!(format!(
        "rs3:prepare:{ticket}:{kind}:{}",
        input["phase"].as_str().unwrap_or_default()
    ));
    input["threadId"] = json!(thread);
    input["runId"] = json!(run);
    input["rs3PreparationAttempt"] = json!(ticket);
    crate::orchestration_runs::command(state, &input)?
        .ok_or("Unknown workspace preparation command".into())
}

pub(crate) fn start(state: &Arc<AppState>, thread: &str, run: &str, ticket: &str) {
    let (sender, mut stop) = oneshot::channel();
    {
        let mut jobs = state.turns.preparations.lock().unwrap();
        if jobs.contains_key(run) {
            return;
        }
        jobs.insert(run.to_owned(), (ticket.to_owned(), sender));
    }
    let state = Arc::clone(state);
    let (thread, run, ticket) = (thread.to_owned(), run.to_owned(), ticket.to_owned());
    tokio::spawn(async move {
        let prepared = {
            let state = Arc::clone(&state);
            let (thread, run, ticket) = (thread.clone(), run.clone(), ticket.clone());
            tokio::task::spawn_blocking(move || {
                let snapshot = state
                    .db
                    .thread_projection(&thread)
                    .ok_or("Thread is unavailable")?;
                let record = list(&snapshot, "runs")
                    .iter()
                    .find(|row| row["id"] == run && row["status"] == "preparing")
                    .ok_or("Run is no longer preparing")?;
                let project = state
                    .db
                    .project(required(&snapshot["thread"], "projectId")?)
                    .ok_or("Project not found")?;
                if record["rs3PreparationStage"] == "script" {
                    return Err(
                        "The previous server stopped while a setup script was running".to_owned(),
                    );
                }
                let already_set_up = record["rs3PreparationStage"] == "ready";
                if !already_set_up {
                    command(
                        &state,
                        &thread,
                        &run,
                        &ticket,
                        "prepared-run.progress",
                        json!({"phase":"worktree"}),
                    )?;
                }
                let workspace = crate::orchestration_workspace::prepare(
                    &state,
                    &thread,
                    &project,
                    record
                        .get("workspacePreparation")
                        .unwrap_or(&record["rs3WorkspaceStrategy"]),
                )?;
                record_workspace(&state, &thread, &run, &ticket, &workspace)?;
                let action = (!already_set_up
                    && snapshot["thread"]["linkOrigin"].is_null()
                    && snapshot["thread"]["delegatedFrom"].is_null()
                    && snapshot["thread"]["runtimeMode"] != "read-only"
                    && workspace.path.is_string())
                .then(|| script(&state.settings.current(), &project).cloned())
                .flatten();
                Ok::<_, String>((project, workspace.path, action))
            })
            .await
            .unwrap_or_else(|_| Err("Workspace preparation could not finish".into()))
        };
        let result = async {
            let (project, path, action) = prepared?;
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return Err("Workspace preparation was stopped".into());
            }
            if let Some(action) = action {
                command(
                    &state,
                    &thread,
                    &run,
                    &ticket,
                    "prepared-run.progress",
                    json!({"phase":"setup"}),
                )?;
                stage(&state, &thread, &run, &ticket, "script")?;
                run_command(
                    &project,
                    path.as_str().ok_or("Workspace path is unavailable")?,
                    required(&action, "command")?,
                    &mut stop,
                )
                .await?;
            }
            stage(&state, &thread, &run, &ticket, "ready")?;
            command(
                &state,
                &thread,
                &run,
                &ticket,
                "prepared-run.release",
                json!({}),
            )
        }
        .await;
        {
            let mut jobs = state.turns.preparations.lock().unwrap();
            if jobs.get(&run).is_some_and(|(active, _)| active == &ticket) {
                jobs.remove(&run);
            }
        }
        if let Err(message) = result {
            let _ = command(
                &state,
                &thread,
                &run,
                &ticket,
                "prepared-run.fail",
                json!({"failure":{
                    "class":"unknown","code":"workspace_preparation_failed","message":message,"retryable":true,
                }}),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn setup_script_respects_project_settings() {
        let project = json!({"id":"p","scripts":[{"id":"local","runOnWorktreeCreate":true}]});
        let settings = json!({"defaultProjectScripts":[{"id":"default","runOnWorktreeCreate":true}],
            "projectSettingsOverrides":{"p":{"defaultProjectScripts":[]}}});
        assert!(script(&settings, &project).is_none());
        assert_eq!(script(&json!({}), &project).unwrap()["id"], "local");
        let folded = json!({"projectSettingsFolded":true,
            "defaultProjectScripts":[{"id":"default","runOnWorktreeCreate":true}]});
        assert_eq!(script(&folded, &project).unwrap()["id"], "default");
    }
}
