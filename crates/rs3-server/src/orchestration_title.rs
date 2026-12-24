use crate::orchestration::list;
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;

const INITIAL_TITLE_PROMPT: &str = r#"Generate a title that will help the user recognize this T3 Code thread weeks later.
Return JSON with keys title and needsRefinement.
Set needsRefinement to true only if the subject is still unknown, such as an unresolved link, "fix this", or an unexplained attachment. Otherwise set it to false.

Before answering, silently reduce the request to:
- Subject: What system, feature, or problem is this really about?
- Outcome: What does the user ultimately want to understand or change?
- Incidental instructions: What only describes how the agent should do the work?

Title the subject and outcome. Discard incidental instructions.

Editorial rules:
{LENGTH}
- Use a compact noun phrase or clear action phrase.
- Capture the umbrella goal when the request lists several symptoms or steps.
- When asked about thread behavior, never include the referenced titles' topics. "[Fix login] why didn't this thread start?" means "Thread Startup Failure". Use linked topics only for requests about that work.
- Name the product change, not the mock, plan, report, branch, or PR used to produce it.
- Models, subagents, tools, output formats, and monitoring instructions do not belong in the title unless they are themselves the topic.
- For reviews, name what is being reviewed and the relevant concern. Avoid generic titles such as "Review PR 123" when linked or attached context reveals the subject.
- For research, name the question domain rather than the requested research process.
- Do not claim the work is complete.
- Do not copy and truncate the user's message.
{AVOID}
- Use attached images as primary context for UI issues.
- When a URL or attachment is the only source of the subject, use available tools to inspect it directly.
- Local git history is not evidence of what a linked PR or issue is about. Never title the thread after branch names, commit messages, or merged commits found in the checkout.
- If a linked PR or issue cannot be read, fall back to the user's stated action plus its number, such as "Take Over PR 8588". This is the one case where a PR or issue number belongs in the title."#;

const REGENERATE_TITLE_PROMPT: &str = r#"Regenerate the title for an existing T3 Code thread so the user can recognize it weeks later.
The previous title was {PREVIOUS}.
Return JSON with keys title and needsRefinement. Set needsRefinement to false.

Determine the title in this order:
1. Read all USER messages first, from first to last, and find the durable subject they share. When the user explicitly switches to a new goal, the new goal is the subject. When the requests grew past the opening one into a broader body of work, such as many changes across one product, that broader work is the subject; the opening and latest requests are each only part of it. Weigh how many requests touch a topic, not how much text, assistant output, or linked context one request has.
2. Use ASSISTANT messages to resolve vague links, unnamed code, and discovered product nouns. Do not promote one assistant finding into the thread subject unless the user adopts it as a new goal.
3. Compare that subject with the previous title. Preserve accurate scope words, especially when earlier content is truncated. Replace the previous title when it is generic, artifact-based, a completion update, or contradicted by the thread.
4. Title the durable subject and desired outcome, not the current workflow state.

Editorial rules:
{LENGTH}
- Use a compact noun phrase or clear action phrase.
- Preserve the umbrella subject when later messages focus on one finding, provider, platform, or implementation detail.
- When asked about thread behavior, never include the referenced titles' topics. "[Fix login] why didn't this thread start?" means "Thread Startup Failure". Use linked topics only for requests about that work.
- A thread progressing through research, planning, implementation, review, CI, merge, and monitoring has usually not changed subjects.
- Ignore deliverables and operations such as mocks, plans, HTML, branches, PRs, tests, CI, commits, merging, and monitoring unless they are the actual topic.
- Models, subagents, tools, output formats, and monitoring instructions do not belong in the title unless they are themselves the topic.
- Treat final operational follow-ups and assistant completion summaries as weak evidence of subject.
- For reviews, name the reviewed feature or system and its durable concern, not one finding from the review.
- For research, name the question domain rather than the research process.
- Do not claim the work is complete.
- Do not copy and truncate a thread message.
{AVOID}
- Use attached images as primary context for UI issues.
- When a URL or attachment is the only source of the subject, use available tools to inspect it directly.
- Local git history is not evidence of what a linked PR or issue is about. Never title the thread after branch names, commit messages, or merged commits found in the checkout.
- If a linked PR or issue cannot be read, fall back to the user's stated action plus its number, such as "Take Over PR 8588". This is the one case where a PR or issue number belongs in the title.
- Keep the previous title unchanged if it still covers the thread. A title that names only one early or recent part of a broader thread is not accurate. Otherwise return a meaningfully improved title, not a cosmetic paraphrase.

Examples of the distinction:
- A subagent-monitoring review that finds a Codex roster bug remains "Review Subagent Monitoring Risks," not "Codex Roster Bug Review."
- A vague failing-test request later identified as a lazy thread-feed mismatch becomes "Fix Lazy Thread Feed Test," not "Prevent Mobile Feed Regressions."
- A QR-sharing overhaul that ends with CI and merge work remains about QR sharing, not the PR lifecycle."#;

fn length_rule(has_instructions: bool) -> &'static str {
    if has_instructions {
        "- Follow the user's title instructions at the end of this prompt. Where they conflict with these rules, including on length and format, they win."
    } else {
        "- 3-8 words, fewer than 40 characters."
    }
}

fn avoid_rule(project_title: Option<&str>, others: &str) -> String {
    match project_title.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!(
            "- Never include the project name ({}); the UI already shows it next to the title. Avoid {others}.",
            serde_json::to_string(name).unwrap_or_default()
        ),
        None => format!("- Avoid project names already visible in the UI, {others}."),
    }
}

/// Builds the title prompt the TypeScript text generation service sends.
pub(crate) fn title_prompt(
    message: &str,
    project_title: Option<&str>,
    previous_title: Option<&str>,
    instructions: &str,
) -> String {
    let has_instructions = !instructions.trim().is_empty();
    let mut suffix = String::new();
    if has_instructions {
        suffix.push_str("\n\nTitle instructions from the user:\n");
        suffix.push_str(&crate::text_generation::limit_section(
            instructions.trim(),
            20_000,
        ));
    }
    match previous_title {
        None => {
            let head = INITIAL_TITLE_PROMPT
                .replace("{LENGTH}", length_rule(has_instructions))
                .replace(
                    "{AVOID}",
                    &avoid_rule(
                        project_title,
                        "quotes, labels, filler, and trailing punctuation",
                    ),
                );
            let message = crate::text_generation::limit_section(message, 8_000);
            format!("{head}\n\nUser message:\n{message}{suffix}")
        }
        Some(previous) => {
            let head = REGENERATE_TITLE_PROMPT
                .replace(
                    "{PREVIOUS}",
                    &serde_json::to_string(previous).unwrap_or_default(),
                )
                .replace("{LENGTH}", length_rule(has_instructions))
                .replace(
                    "{AVOID}",
                    &avoid_rule(
                        project_title,
                        "PR numbers, quotes, labels, filler, and trailing punctuation",
                    ),
                );
            let chars: Vec<char> = message.chars().collect();
            let message = if chars.len() <= 8_000 {
                message.to_owned()
            } else {
                format!(
                    "[Earlier content truncated]\n\n{}",
                    chars[chars.len() - 8_000..].iter().collect::<String>()
                )
            };
            format!("{head}\n\nThread contents:\n{message}{suffix}")
        }
    }
}

/// Reads the title from a model reply, rejecting the placeholder "title".
pub(crate) fn title_from_reply(reply: &str) -> Option<String> {
    let raw = crate::text_generation::extract_json_object(reply)
        .and_then(|value| value["title"].as_str().map(str::to_owned))
        .unwrap_or_else(|| reply.to_owned());
    let title = crate::text_generation::sanitize_thread_title(&raw);
    (title.to_lowercase() != "title").then_some(title)
}

pub(crate) fn generate(
    state: &Arc<AppState>,
    thread: &str,
    request: &str,
    initial: Option<&Value>,
) {
    let initial = initial.cloned();
    let state = Arc::clone(state);
    let thread = thread.to_owned();
    let request = request.to_owned();
    tokio::spawn(async move {
        let Some(projection) = state.db.thread_projection(&thread) else {
            return;
        };
        let row = &projection["thread"];
        if row["titleRegeneration"]["requestId"] != request || row["titleRenamed"] == true {
            return;
        }
        let settings = state.settings.current();
        let project = row["projectId"].as_str().unwrap_or_default();
        let selection = settings["projectSettingsOverrides"][project]
            .get("textGenerationModelSelection")
            .unwrap_or(&settings["textGenerationModelSelection"]);
        let instructions = settings["projectSettingsOverrides"][project]["threadTitleInstructions"]
            .as_str()
            .or_else(|| settings["threadTitleInstructions"].as_str())
            .unwrap_or_default();
        let messages: Vec<_> = if let Some(initial) = &initial {
            vec![format!(
                "User: {}",
                initial["text"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(4500)
                    .collect::<String>()
            )]
        } else {
            list(&projection, "visibleTurnItems")
                .iter()
                .rev()
                .filter_map(|row| {
                    let item = &row["item"];
                    let role = match item["type"].as_str()? {
                        "user_message" => "User",
                        "assistant_message" => "Assistant",
                        _ => return None,
                    };
                    let text = item["text"].as_str()?;
                    Some(format!(
                        "{role}: {}",
                        text.chars().take(1000).collect::<String>()
                    ))
                })
                .take(8)
                .collect()
        };
        let mut completion = json!({"commandId":format!("{request}:title-complete"),"threadId":thread,
            "requestId":request,"type":"thread.title.regeneration.complete"});
        let project_title = row["projectId"]
            .as_str()
            .and_then(|project| state.db.project(project))
            .and_then(|project| project["title"].as_str().map(str::to_owned));
        if messages.is_empty() {
            if initial.is_none() {
                completion["outcome"] = json!({"status":"unchanged"});
            }
        } else {
            let message = messages.into_iter().rev().collect::<Vec<_>>().join("\n\n");
            let previous = if initial.is_some() {
                None
            } else {
                row["title"].as_str()
            };
            let prompt = title_prompt(&message, project_title.as_deref(), previous, instructions);
            let cwd = state.t3_home.join("scratch");
            let title = if std::fs::create_dir_all(&cwd).is_ok() {
                crate::text_generation::generate_for_selection(
                    &state,
                    selection,
                    Some(&cwd.to_string_lossy()),
                    &prompt,
                )
                .await
                .ok()
                .and_then(|reply| title_from_reply(&reply))
            } else {
                None
            };
            if let Some(title) = title.filter(|title| row["title"] != *title) {
                completion["title"] = json!(title);
                if initial.is_none() {
                    completion["outcome"] = json!({"status":"renamed"});
                }
            } else if initial.is_none() {
                completion["outcome"] =
                    json!({"status":"failed","message":"Title generation did not return a title."});
            }
        }
        if let Ok(sequence) = state.db.thread_command(&completion, &crate::threads::now()) {
            crate::threads::publish_shell(&state, &thread, sequence);
            crate::threads::publish_thread(&state, &thread);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_titles_from_json_replies() {
        assert_eq!(
            title_from_reply("```json\n{\"title\": \"Update thread search\"}\n```").as_deref(),
            Some("Update thread search")
        );
        assert!(title_from_reply("{\"title\": \"title\"}").is_none());
    }

    #[test]
    fn title_prompts_follow_the_typescript_wording() {
        let initial = title_prompt("Fix login", Some("Web"), None, "");
        assert!(initial.starts_with("Generate a title that will help the user recognize"));
        assert!(initial.contains("- Never include the project name (\"Web\")"));
        assert!(initial.ends_with("User message:\nFix login"));
        let regen = title_prompt("User: hi", None, Some("Old"), "short");
        assert!(regen.contains("The previous title was \"Old\"."));
        assert!(regen.contains("Title instructions from the user:\nshort"));
    }
}
