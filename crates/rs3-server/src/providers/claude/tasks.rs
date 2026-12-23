use super::process::{string, DRIVER};
use crate::db::ClaudeRun;
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub(super) fn valid_task(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

#[derive(Default)]
pub(super) struct Tasks {
    entries: HashMap<String, Task>,
    roster: HashSet<String>,
}

struct Task {
    tool: Option<String>,
    kind: &'static str,
    background: bool,
    state: Value,
    file: Option<PathBuf>,
    offset: u64,
    partial: Vec<u8>,
}

impl Tasks {
    pub fn pending(&self) -> bool {
        !self.roster.is_empty()
            || self
                .entries
                .values()
                .any(|t| t.background && t.state["status"] == "running")
    }

    pub fn stop_id(&self, id: &str) -> Option<&str> {
        self.entries.iter().find_map(|(native, task)| {
            (task.state["id"] == id && task.state["status"] == "running").then_some(native.as_str())
        })
    }

    pub fn has_tail(&self) -> bool {
        self.entries
            .values()
            .any(|t| t.kind == "command" && t.tool.is_some() && t.state["status"] == "running")
    }

    pub fn event(
        &mut self,
        state: &AppState,
        run: &ClaudeRun,
        native: Option<&str>,
        frame: &Value,
    ) -> bool {
        if frame["type"] != "system" {
            return false;
        }
        let subtype = frame["subtype"].as_str().unwrap_or_default();
        if subtype == "background_tasks_changed" {
            self.roster = frame["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| string(t, "task_id"))
                .filter(|id| valid_task(id))
                .map(str::to_owned)
                .collect();
            self.publish(state, run, native);
            return true;
        }
        let Some(id) = string(frame, "task_id").filter(|id| valid_task(id)) else {
            return false;
        };
        match subtype {
            "task_started" => {
                let kind = match frame["task_type"].as_str() {
                    Some("local_agent" | "remote_agent") | None
                        if frame["subagent_type"].is_string() =>
                    {
                        "subagent"
                    }
                    Some("local_agent" | "remote_agent") => "subagent",
                    Some("local_bash") => "command",
                    _ => "background_task",
                };
                let tool = string(frame, "tool_use_id").map(str::to_owned);
                let background = frame["is_backgrounded"] == true || self.roster.contains(id);
                let node_id = format!("claude-task:{}:{id}", run.run);
                let parent = string(frame, "parent_task_id")
                    .and_then(|id| self.entries.get(id))
                    .and_then(|p| p.state["id"].as_str())
                    .unwrap_or(&run.node);
                let node = json!({"id":node_id,"threadId":run.thread,"runId":run.run,"parentNodeId":parent,
                    "origin":"provider_native","createdBy":"agent","driver":DRIVER,"providerInstanceId":run.provider,
                    "providerThreadId":native.map(|id|run.provider_thread(id)),"childThreadId":null,
                    "nativeTaskRef":{"driver":DRIVER,"nativeId":id,"strength":"strong"},
                    "prompt":frame["prompt"].as_str().unwrap_or_default(),"title":string(frame,"description"),
                    "model":string(frame,"model"),"status":"running","result":null,
                    "startedAt":now(),"completedAt":null,"updatedAt":now()});
                self.entries.insert(
                    id.into(),
                    Task {
                        tool,
                        kind,
                        background,
                        state: node,
                        file: None,
                        offset: 0,
                        partial: Vec::new(),
                    },
                );
            }
            "task_progress" | "task_updated" | "task_notification" => {
                let Some(task) = self.entries.get_mut(id) else {
                    return false;
                };
                if task.state["status"] != "running" {
                    return false;
                }
                if subtype == "task_notification" {
                    let status = match frame["status"].as_str() {
                        Some("completed") => "completed",
                        Some("stopped" | "cancelled") => "cancelled",
                        _ => "failed",
                    };
                    task.state["status"] = json!(status);
                    task.state["completedAt"] = json!(now());
                    task.state["result"] = json!(string(frame, "summary"));
                    self.roster.remove(id);
                } else if let Some(progress) =
                    string(frame, "description").or_else(|| string(frame, "last_tool_name"))
                {
                    task.state["progress"] = json!(progress);
                }
                task.state["updatedAt"] = json!(now());
            }
            _ => return false,
        }
        if let Some(task) = self.entries.get(id).filter(|task| task.kind == "subagent") {
            let _ = state.db.claude_subagent(run, native, &task.state);
        }
        self.publish(state, run, native);
        true
    }

    pub fn child_frame(
        &mut self,
        state: &AppState,
        run: &ClaudeRun,
        native: Option<&str>,
        frame: &Value,
    ) -> bool {
        let Some(owner) = string(frame, "parent_tool_use_id") else {
            return false;
        };
        let Some(task) = self
            .entries
            .values_mut()
            .find(|t| t.tool.as_deref() == Some(owner) && t.kind == "subagent")
        else {
            return false;
        };
        if let Some(text) = frame["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["text"].as_str())
            .last()
        {
            task.state["progress"] = json!(text.chars().take(4096).collect::<String>());
            task.state["updatedAt"] = json!(now());
            let _ = state.db.claude_subagent(run, native, &task.state);
            return true;
        }
        false
    }

    pub fn settle(
        &mut self,
        state: &AppState,
        run: &ClaudeRun,
        native: Option<&str>,
        status: &str,
    ) {
        for task in self.entries.values_mut() {
            if task.state["status"] == "running" {
                task.state["status"] = json!(if status == "completed" {
                    "completed"
                } else {
                    "cancelled"
                });
                task.state["completedAt"] = json!(now());
                task.state["updatedAt"] = json!(now());
                if task.kind == "subagent" {
                    let _ = state.db.claude_subagent(run, native, &task.state);
                }
            }
        }
        self.roster.clear();
        self.publish(state, run, native);
    }

    fn publish(&self, state: &AppState, run: &ClaudeRun, native: Option<&str>) {
        let Some(native) = native else {
            return;
        };
        let mut tasks: Vec<_> = self
            .entries
            .iter()
            .filter(|(id, t)| {
                t.state["status"] == "running" && (t.background || self.roster.contains(*id))
            })
            .map(|(id, t)| {
                let item = t
                    .tool
                    .as_deref()
                    .map(|tool| format!("claude-tool:{}:{tool}", run.run));
                let mut task =
                    json!({"kind":t.kind,"taskId":id,"sourceThreadId":run.thread,"runId":run.run});
                if let Some(tool) = &t.tool {
                    task["nativeItemId"] = json!(tool);
                }
                if let Some(item) = item {
                    task["itemId"] = json!(item);
                }
                if let Some(title) = t.state["title"].as_str() {
                    task["description"] = json!(title);
                }
                task
            })
            .collect();
        tasks.sort_by(|a, b| a["taskId"].as_str().cmp(&b["taskId"].as_str()));
        let _ = state.db.claude_background(run, native, &json!(tasks));
        publish_shell(state, &run.thread, state.db.max_sequence());
        publish_thread(state, &run.thread);
    }

    pub async fn read_outputs(
        &mut self,
        root: &Path,
        native: &str,
        final_read: bool,
    ) -> Vec<(String, String)> {
        let mut output = Vec::new();
        for (id, task) in &mut self.entries {
            if task.kind != "command" || (!final_read && task.state["status"] != "running") {
                continue;
            }
            let Some(tool) = &task.tool else {
                continue;
            };
            if task.file.is_none() {
                task.file = locate(root, native, id).await;
            }
            if let Some(file) = &task.file {
                if let Some(chunk) =
                    read_delta(file, &mut task.offset, &mut task.partial, final_read).await
                {
                    output.push((tool.clone(), chunk));
                }
            }
        }
        output
    }
}

async fn locate(root: &Path, native: &str, task: &str) -> Option<PathBuf> {
    if uuid::Uuid::parse_str(native).is_err() || !valid_task(task) {
        return None;
    }
    let root = tokio::fs::canonicalize(root).await.ok()?;
    let mut users = tokio::fs::read_dir(&root).await.ok()?;
    while let Ok(Some(user)) = users.next_entry().await {
        if !user.file_type().await.is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(mut projects) = tokio::fs::read_dir(user.path()).await else {
            continue;
        };
        while let Ok(Some(project)) = projects.next_entry().await {
            if !project.file_type().await.is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let file = project
                .path()
                .join(native)
                .join("tasks")
                .join(format!("{task}.output"));
            if let Ok(path) = tokio::fs::canonicalize(file).await {
                if path.starts_with(&root) {
                    return Some(path);
                }
            }
        }
    }
    None
}

async fn read_delta(
    path: &Path,
    offset: &mut u64,
    partial: &mut Vec<u8>,
    final_read: bool,
) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let info = file.metadata().await.ok()?;
    if !info.is_file() {
        return None;
    }
    let size = info.len();
    if size < *offset {
        *offset = 0;
        partial.clear();
    }
    let start = (*offset).max(size.saturating_sub(256 * 1024));
    if start > *offset {
        partial.clear();
    }
    file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    let mut bytes = std::mem::take(partial);
    let read = file.take(size - start).read_to_end(&mut bytes).await.ok()?;
    *offset = start + read as u64;
    let length = match std::str::from_utf8(&bytes) {
        Err(err) if err.error_len().is_none() && !final_read => err.valid_up_to(),
        _ => bytes.len(),
    };
    partial.extend_from_slice(&bytes[length..]);
    (length > 0).then(|| String::from_utf8_lossy(&bytes[..length]).into_owned())
}
