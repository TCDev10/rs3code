//! Predicted next-user-prompt for `orchestration.subscribePromptSuggestion`.
//!
//! After a completed turn, when settings.promptSuggestionsEnabled is on, the
//! server asks Codex for a short next message and stores it per thread. The
//! stream emits the current value (or null) and later changes.

use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::broadcast;

const MAX_PROMPT_SUGGESTIONS: usize = 64;
const SUGGESTION_PROMPT: &str = "Predict the next message the user will send in this conversation. Reply with only that message, written as the user would type it, in under 20 words. Do not use tools. If there is no clear next step, reply with nothing.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub run_id: String,
    pub text: String,
}

pub struct PromptSuggestions {
    store: Mutex<HashMap<String, Suggestion>>,
    pub changes: broadcast::Sender<(String, Option<Suggestion>)>,
}

impl PromptSuggestions {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(HashMap::new()),
            changes: broadcast::channel(64).0,
        }
    }

    pub fn get(&self, thread_id: &str) -> Option<Suggestion> {
        self.store.lock().unwrap().get(thread_id).cloned()
    }

    pub fn set(&self, thread_id: &str, suggestion: Suggestion) {
        let mut store = self.store.lock().unwrap();
        store.remove(thread_id);
        store.insert(thread_id.to_string(), suggestion.clone());
        while store.len() > MAX_PROMPT_SUGGESTIONS {
            if let Some(oldest) = store.keys().next().cloned() {
                store.remove(&oldest);
            } else {
                break;
            }
        }
        drop(store);
        let _ = self.changes.send((thread_id.to_string(), Some(suggestion)));
    }

    pub fn clear(&self, thread_id: &str) {
        let removed = self.store.lock().unwrap().remove(thread_id).is_some();
        if removed {
            let _ = self.changes.send((thread_id.to_string(), None));
        }
    }

    pub fn payload(&self, state: &AppState, thread_id: &str) -> Value {
        match self.get(thread_id) {
            Some(s) if state.db.thread_payload(thread_id).is_some() => {
                json!({ "runId": s.run_id, "text": s.text })
            }
            _ => Value::Null,
        }
    }
}

pub fn enabled(state: &AppState) -> bool {
    state
        .settings
        .current()
        .get("promptSuggestionsEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn resolve_suggestion_model(settings: &Value, run_model: Option<&str>) -> Option<String> {
    settings
        .get("promptSuggestionModelSelection")
        .and_then(|sel| sel.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| run_model.map(str::trim).filter(|m| !m.is_empty()))
        .map(str::to_owned)
}

/// Best-effort sample after a completed Codex turn. Failures leave the previous value.
pub fn sample_after_completed_turn(state: Arc<AppState>, thread_id: String, run_id: String) {
    if !enabled(&state) {
        return;
    }
    tokio::spawn(async move {
        let Some(projection) = state.db.thread_projection(&thread_id) else {
            return;
        };
        let messages = projection["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let text_for = |role: &str| {
            messages
                .iter()
                .rev()
                .find_map(|message| {
                    if message["runId"] == run_id && message["role"] == role {
                        message["text"].as_str().map(str::to_owned)
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
        };
        let user_text = text_for("user");
        let assistant_text = text_for("assistant");
        if assistant_text.trim().is_empty() {
            return;
        }
        let cwd = crate::threads::thread_cwd(&state, &projection["thread"]);
        let run_model = projection["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == run_id))
            .and_then(|run| run["modelSelection"]["model"].as_str());
        let settings = state.settings.current();
        let model = resolve_suggestion_model(&settings, run_model);
        sample_after_turn(
            state,
            thread_id,
            run_id,
            user_text,
            assistant_text,
            cwd,
            model,
        )
        .await;
    });
}

/// Best-effort sample after a completed turn. Failures leave the previous value.
pub async fn sample_after_turn(
    state: Arc<AppState>,
    thread_id: String,
    run_id: String,
    user_text: String,
    assistant_text: String,
    cwd: String,
    model: Option<String>,
) {
    if !enabled(&state) {
        return;
    }
    if assistant_text.trim().is_empty() {
        return;
    }
    let prompt =
        format!("{SUGGESTION_PROMPT}\n\nUser:\n{user_text}\n\nAssistant:\n{assistant_text}");
    let Ok(text) = sample_codex(&cwd, model.as_deref(), &prompt).await else {
        return;
    };
    let suggestion = text.trim().to_string();
    if suggestion.is_empty() || suggestion.starts_with("Delegated task") {
        return;
    }
    if suggestion.eq_ignore_ascii_case(user_text.trim()) {
        return;
    }
    if state.db.thread_payload(&thread_id).is_none() {
        return;
    }
    state.prompt_suggestions.set(
        &thread_id,
        Suggestion {
            run_id,
            text: suggestion,
        },
    );
}

async fn sample_codex(cwd: &str, model: Option<&str>, prompt: &str) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg("codex");
        c
    } else {
        tokio::process::Command::new("codex")
    };
    cmd.arg("exec")
        .arg("--json")
        .arg("--skip-git-repo-check")
        .arg("-s")
        .arg("read-only")
        .arg("-c")
        .arg("model_reasoning_effort=\"low\"");
    if let Some(model) = model {
        cmd.arg("-m").arg(model);
    }
    // Pass the prompt over stdin (`-`) instead of argv so Windows cmd.exe never
    // interprets shell metacharacters or truncates multi-line conversation text.
    cmd.arg("-");
    cmd.current_dir(cwd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start codex: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut reply = String::new();
    let read = async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if event.get("type").and_then(Value::as_str) == Some("item.completed") {
                if let Some(item) = event.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            if !reply.is_empty() {
                                reply.push('\n');
                            }
                            reply.push_str(t);
                        }
                    }
                }
            }
        }
        let _ = child.wait().await;
        Ok::<_, String>(reply)
    };
    match tokio::time::timeout(std::time::Duration::from_secs(45), read).await {
        Ok(result) => result,
        Err(_) => {
            let _ = child.kill().await;
            Err("prompt suggestion timed out".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_suggestion_model_prefers_explicit_setting_then_run_model() {
        assert_eq!(
            resolve_suggestion_model(
                &json!({ "promptSuggestionModelSelection": { "instanceId": "codex", "model": "gpt-5-mini" } }),
                Some("gpt-5")
            )
            .as_deref(),
            Some("gpt-5-mini")
        );
        assert_eq!(
            resolve_suggestion_model(
                &json!({ "promptSuggestionModelSelection": null }),
                Some("gpt-5")
            )
            .as_deref(),
            Some("gpt-5")
        );
        assert_eq!(resolve_suggestion_model(&json!({}), Some("  ")), None);
    }

    #[test]
    fn stores_and_clears_per_thread() {
        let store = PromptSuggestions::new();
        store.set(
            "t1",
            Suggestion {
                run_id: "run-1".into(),
                text: "Add tests".into(),
            },
        );
        assert_eq!(store.get("t1").unwrap().text, "Add tests");
        store.clear("t1");
        assert!(store.get("t1").is_none());
    }

    #[test]
    fn caps_store_size() {
        let store = PromptSuggestions::new();
        for i in 0..(MAX_PROMPT_SUGGESTIONS + 3) {
            store.set(
                &format!("t{i}"),
                Suggestion {
                    run_id: format!("r{i}"),
                    text: "next".into(),
                },
            );
        }
        let n = store.store.lock().unwrap().len();
        assert!(n <= MAX_PROMPT_SUGGESTIONS);
    }
}
