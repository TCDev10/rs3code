use crate::codex_projection::Turn;
use crate::codex_store::field;
use crate::db::Database;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn nonempty(value: &Value, fallback: &str) -> String {
    value
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
        .into()
}

pub(super) fn status(value: &str) -> &str {
    match value {
        "completed" | "done" => "completed",
        "interrupted" => "interrupted",
        "failed" | "errored" | "declined" | "notFound" => "failed",
        "cancelled" | "canceled" | "shutdown" => "cancelled",
        "pendingInit" | "pending" => "pending",
        _ => "running",
    }
}

pub(super) fn event(
    db: &Database,
    turn: &mut Turn,
    method: &str,
    p: &Value,
) -> Result<bool, String> {
    let native = field(p, "itemId");
    let delta = field(p, "delta");
    let mut changed = true;
    match method {
        "item/agentMessage/delta" => {
            turn.item(
                db,
                native,
                "assistant_message",
                json!({"streaming":true}),
                "running",
                Some(("text", delta)),
            )?;
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            turn.item(
                db,
                native,
                "reasoning",
                json!({"streaming":true}),
                "running",
                Some(("text", delta)),
            )?;
        }
        "item/plan/delta" => {
            turn.item(
                db,
                native,
                "proposed_plan",
                json!({"streaming":true}),
                "running",
                Some(("markdown", delta)),
            )?;
        }
        "item/commandExecution/outputDelta" => {
            turn.item(
                db,
                native,
                "command_execution",
                json!({}),
                "running",
                Some(("output", delta)),
            )?;
        }
        "item/fileChange/outputDelta" => {
            if let Some(path) = p["path"].as_str().filter(|v| !v.is_empty()) {
                turn.item(
                    db,
                    native,
                    "file_change",
                    json!({"fileName":path}),
                    "running",
                    Some(("diffStr", delta)),
                )?;
            } else {
                return Ok(false);
            }
        }
        "item/mcpToolCall/progress" => {
            turn.item(
                db,
                native,
                "dynamic_tool",
                json!({"output":p["message"]}),
                "running",
                None,
            )?;
        }
        "turn/plan/updated" => {
            let steps: Vec<_> = p["plan"].as_array().into_iter().flatten().enumerate()
                .filter_map(|(i,step)|{
                    let text = field(step,"step").trim();
                    (!text.is_empty()).then(||json!({"id":format!("step-{}",i+1),"text":text,"status":match field(step,"status") {
                        "completed"=>"completed", "inProgress"=>"running", _=>"pending"
                    }}))
                }).collect();
            let status =
                if !steps.is_empty() && steps.iter().all(|step| step["status"] == "completed") {
                    "completed"
                } else {
                    "running"
                };
            let mut data = json!({"steps":steps});
            if let Some(explanation) = p["explanation"].as_str() {
                data["explanation"] = json!(explanation);
            }
            turn.item(db, "todo", "todo_list", data, status, None)?;
        }
        "item/started" | "item/completed" => {
            let item = &p["item"];
            let id = field(item, "id");
            if id.is_empty() {
                return Ok(false);
            }
            let complete = method == "item/completed";
            let mut phase = if complete { "completed" } else { "running" };
            let (kind, data) = match field(item, "type") {
                "agentMessage" => {
                    let mut data = json!({"streaming":!complete});
                    if complete || !field(item, "text").is_empty() {
                        data["text"] = json!(field(item, "text"));
                    }
                    if matches!(field(item, "phase"), "commentary" | "final_answer") {
                        data["phase"] = item["phase"].clone();
                    }
                    ("assistant_message", data)
                }
                "reasoning" => {
                    let summary = item["summary"]
                        .as_array()
                        .filter(|v| !v.is_empty())
                        .or_else(|| item["content"].as_array());
                    let parts: Vec<_> = summary
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    let mut data = json!({"streaming":!complete});
                    if !parts.is_empty() {
                        data["text"] = json!(parts.join("\n\n"));
                    }
                    ("reasoning", data)
                }
                "plan" => {
                    let mut data = json!({"streaming":!complete});
                    if complete || !field(item, "text").is_empty() {
                        data["markdown"] = json!(field(item, "text"));
                    }
                    ("proposed_plan", data)
                }
                "commandExecution" => {
                    if complete && item["status"].is_string() {
                        phase = status(field(item, "status"));
                    }
                    let mut data = json!({"input":field(item,"command")});
                    if item["aggregatedOutput"].is_string() {
                        data["output"] = item["aggregatedOutput"].clone();
                    }
                    if let Some(code) = item["exitCode"].as_i64() {
                        data["exitCode"] = json!(code);
                        data["outputIndicatesFailure"] = json!(code != 0);
                    }
                    ("command_execution", data)
                }
                "fileChange" => {
                    if complete && item["status"].is_string() {
                        phase = status(field(item, "status"));
                    }
                    let mut changed = item["changes"].as_array().into_iter().flatten();
                    let first = changed.next().filter(|v| !field(v, "path").is_empty());
                    let Some(first) = first else {
                        return Ok(false);
                    };
                    let entries: Vec<_> = std::iter::once(first).chain(changed).filter(|v|!field(v,"path").is_empty())
                        .map(|v|json!({"path":v["path"],"operation":nonempty(&v["kind"]["type"],"update")})).collect();
                    (
                        "file_change",
                        json!({"fileName":first["path"],"diffStr":field(first,"diff"),"changes":entries}),
                    )
                }
                "mcpToolCall" | "dynamicToolCall" | "imageGeneration" | "imageView" => {
                    if complete && item["status"].is_string() {
                        phase = status(field(item, "status"));
                    }
                    let mut data = json!({"toolName":item.get("tool").cloned().unwrap_or_else(||json!(field(item,"type"))),"input":item["arguments"]});
                    if complete {
                        data["output"] = ["result", "contentItems", "error", "revisedPrompt"]
                            .iter()
                            .find_map(|k| item.get(*k).filter(|v| !v.is_null()))
                            .cloned()
                            .unwrap_or(Value::Null);
                    }
                    ("dynamic_tool", data)
                }
                "webSearch" => ("web_search", json!({"patterns":[field(item,"query")]})),
                "contextCompaction" => ("compaction", json!({"driver":"codex"})),
                "subAgentActivity" => {
                    let child = field(item, "agentThreadId");
                    if child.is_empty() {
                        return Ok(false);
                    }
                    match field(item, "kind") {
                        "started" | "interacted"
                            if !turn.knows_agent(child)
                                && turn.provider_thread["nativeThreadRef"]["nativeId"] != child =>
                        {
                            let mut data = agent_data(turn, item, &Value::Null);
                            data["title"] = json!(nonempty(&item["agentPath"], "Subagent"));
                            turn.agent(db, child, child, data, "running")?;
                        }
                        terminal @ ("completed" | "interrupted") if turn.knows_agent(child) => {
                            turn.agent_status(db, child, &Value::Null, terminal)?;
                        }
                        _ => return Ok(false),
                    }
                    return Ok(true);
                }
                "collabAgentToolCall" => {
                    if field(item, "tool") == "spawnAgent"
                        && item["agentsStates"]
                            .as_object()
                            .is_some_and(|s| !s.is_empty())
                    {
                        for (native, agent) in item["agentsStates"].as_object().unwrap() {
                            let mut data = agent_data(turn, item, agent);
                            data["title"] = json!(nonempty(&item["model"], "Subagent"));
                            turn.agent(db, native, native, data, status(field(agent, "status")))?;
                        }
                        return Ok(true);
                    }
                    if let Some(agents) = item["agentsStates"].as_object() {
                        for (native, agent) in agents {
                            turn.agent_status(db, native, agent, status(field(agent, "status")))?;
                        }
                    }
                    (
                        "dynamic_tool",
                        json!({"toolName":item["tool"],"input":item["receiverThreadIds"],"output":item["agentsStates"]}),
                    )
                }
                _ => return Ok(false),
            };
            turn.item(db, id, kind, data, phase, None)?;
        }
        _ => changed = false,
    }
    Ok(changed)
}

fn agent_data(turn: &Turn, item: &Value, agent: &Value) -> Value {
    json!({"origin":"provider_native","driver":"codex","providerInstanceId":turn.run["providerInstanceId"],
        "childThreadId":null,"prompt":field(item,"prompt"),"result":agent["message"]})
}

pub(super) struct RuntimeRequest {
    pub id: Value,
    method: String,
    params: Value,
    questions: HashMap<String, (String, bool)>,
}

impl RuntimeRequest {
    pub fn from_frame(frame: &Value) -> Option<(Self, String, Value)> {
        let method = field(frame, "method");
        let p = &frame["params"];
        let kind = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => "command",
            "item/fileChange/requestApproval" | "applyPatchApproval" => "file-change",
            "item/permissions/requestApproval" => permission_kind(&p["permissions"]),
            "mcpServer/elicitation/request" => "mcp-elicitation",
            "item/tool/requestUserInput" => "user_input",
            _ => return None,
        };
        let mut questions = HashMap::new();
        let data = if kind == "user_input" {
            let cards: Vec<_> = p["questions"].as_array().into_iter().flatten().enumerate().map(|(i,q)|{
                let id = nonempty(&q["id"],&format!("question-{}",i+1));
                questions.insert(id.clone(),(field(q,"id").into(),q["isSecret"].as_bool().unwrap_or(false)));
                let options: Vec<_> = q["options"].as_array().into_iter().flatten().enumerate().map(|(i,o)| {
                    let label = nonempty(&o["label"], &format!("Option {}",i+1));
                    json!({"label":label,"description":nonempty(&o["description"],&label),"value":o["label"]})
                }).collect();
                json!({"id":id,"header":nonempty(&q["header"],"Question"),"question":nonempty(&q["question"],"Choose an answer."),
                    "options":options,"allowCustomAnswer":q["isOther"].as_bool().unwrap_or(false)})
            }).collect();
            json!({"questions":cards})
        } else {
            let mut data = json!({"requestKind":kind});
            if let Some(prompt) = p
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| p["message"].as_str())
            {
                data["prompt"] = json!(prompt);
            }
            if let Some(reason) = p["reason"].as_str() {
                data["reason"] = json!(reason);
            }
            if kind == "mcp-elicitation" {
                data["appName"] = json!(mcp_name(p));
                data["options"] = json!(mcp_options(p));
            }
            if let Some(choices) = p["availableDecisions"].as_array() {
                let mut options = Vec::new();
                for (decision, label) in [
                    ("accept", "Allow once"),
                    ("acceptForSession", "Allow for this session"),
                    ("decline", "Decline"),
                    ("cancel", "Cancel"),
                ] {
                    if choices.iter().any(|c| c == decision) || decision == "decline" {
                        options.push(json!({"decision":decision,"label":label}));
                    }
                }
                data["options"] = json!(options);
            }
            data
        };
        Some((
            Self {
                id: frame["id"].clone(),
                method: method.into(),
                params: p.clone(),
                questions,
            },
            kind.into(),
            data,
        ))
    }

    pub fn delivered(&self, native: &Value) -> bool {
        &self.id == native
    }

    pub fn response(&self, cmd: &Value) -> Result<(Value, Value), String> {
        let mut saved = cmd.clone();
        let result = if self.method == "item/tool/requestUserInput" {
            let dismiss = cmd["type"] == "thread.user-input.dismiss";
            let answers = cmd["answers"].as_object();
            if !dismiss && answers.is_none() {
                return Err("Codex needs answers for this request".into());
            }
            let mut input = Map::new();
            let mut visible = Map::new();
            for (id, value) in answers.into_iter().flatten() {
                if let Some((native, secret)) = self.questions.get(id) {
                    let strings: Vec<_> = match value {
                        Value::Array(values) => values.iter().map(answer_string).collect(),
                        Value::Null => Vec::new(),
                        value => vec![answer_string(value)],
                    };
                    input.insert(native.clone(), json!({"answers":strings}));
                    if !secret {
                        visible.insert(id.clone(), value.clone());
                    }
                }
            }
            saved["answers"] = json!(visible);
            if let Some(attachments) = saved["attachmentsByQuestionId"].as_object_mut() {
                attachments.retain(|id, files| {
                    !dismiss
                        && self.questions.get(id).is_some_and(|(_, secret)| !*secret)
                        && files.as_array().is_some_and(|files| !files.is_empty())
                });
            }
            json!({"answers":input})
        } else {
            if cmd["type"] == "thread.user-input.dismiss" {
                return Err("Only Codex questions can be dismissed".into());
            }
            let original_decision = field(cmd, "decision");
            let decision = match original_decision {
                "accept" => "accept",
                "acceptForSession" | "acceptAlways" => "acceptForSession",
                "decline" => "decline",
                "cancel" => "cancel",
                _ => return Err("Codex needs an approval decision".into()),
            };
            let accepted = matches!(decision, "accept" | "acceptForSession");
            if accepted
                && self.params["availableDecisions"]
                    .as_array()
                    .is_some_and(|choices| !choices.iter().any(|v| v == decision))
            {
                return Err("Codex did not offer that approval decision".into());
            }
            match self.method.as_str() {
                "item/permissions/requestApproval" => json!({
                    "scope":if original_decision=="acceptForSession" {"session"} else {"turn"},
                    "permissions":if matches!(original_decision,"accept"|"acceptForSession") {self.params["permissions"].clone()} else {json!({})}
                }),
                "mcpServer/elicitation/request" => {
                    if !mcp_options(&self.params)
                        .iter()
                        .any(|option| option["decision"] == original_decision)
                    {
                        return Err("Codex did not offer that approval decision".into());
                    }
                    mcp_response(&self.params, original_decision)
                }
                "execCommandApproval" | "applyPatchApproval" => json!({"decision":match decision {
                    "accept"=>json!("approved"),"acceptForSession"=>json!("approved_for_session"),
                    "decline"=>json!({"denied":{"rejection":"User declined the request."}}),
                    _=>json!("abort")
                }}),
                _ => json!({"decision":decision}),
            }
        };
        Ok((json!({"id":self.id,"result":result}), saved))
    }
}

fn answer_string(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn permission_kind(permissions: &Value) -> &'static str {
    let fs = &permissions["fileSystem"];
    let has_access = |access: &str| {
        fs[access].as_array().is_some_and(|paths| !paths.is_empty())
            || fs["entries"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry["access"] == access))
    };
    if has_access("write") {
        "file-change"
    } else if has_access("read") {
        "file-read"
    } else {
        "command"
    }
}

fn mcp_name(params: &Value) -> &str {
    let meta = &params["_meta"];
    [
        "app_name",
        "appName",
        "app",
        "connector_name",
        "connectorName",
    ]
    .into_iter()
    .find_map(|key| meta[key].as_str().filter(|v| !v.trim().is_empty()))
    .or_else(|| {
        params["serverName"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
    })
    .unwrap_or("MCP server")
}

fn persistence(value: &str) -> Option<&'static str> {
    let value = value.to_ascii_lowercase();
    if value.contains("session") {
        Some("session")
    } else if ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|kind| value.contains(kind))
    {
        Some("always")
    } else {
        None
    }
}

fn mcp_response(params: &Value, decision: &str) -> Value {
    if matches!(decision, "decline" | "cancel") {
        return json!({"action":decision});
    }
    if params["mode"] == "url" {
        return json!({"action":"cancel"});
    }
    let persistence_mode = match decision {
        "acceptAlways" => Some("always"),
        "acceptForSession" => Some("session"),
        _ => None,
    };
    let form = &params["requestedSchema"];
    let mut content = Map::new();
    for (key, schema) in form["properties"].as_object().into_iter().flatten() {
        let options: Vec<_> = if let Some(one_of) = schema["oneOf"].as_array() {
            one_of.iter().filter_map(|v| v["const"].as_str()).collect()
        } else {
            schema["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        let chosen = options.into_iter().find(|value| match persistence_mode {
            Some(mode) => persistence(value) == Some(mode),
            None => {
                let normalized = value.to_ascii_lowercase().replace(['-', '_'], " ");
                matches!(
                    normalized.trim(),
                    "once"
                        | "once only"
                        | "allow"
                        | "allow once"
                        | "approve"
                        | "approve once"
                        | "accept"
                        | "accept once"
                        | "allow this time"
                )
            }
        });
        if let Some(value) = chosen {
            content.insert(key.clone(), json!(value));
        } else if schema["type"] == "boolean"
            && (key.eq_ignore_ascii_case("persist")
                || [
                    key.as_str(),
                    field(schema, "title"),
                    field(schema, "description"),
                ]
                .iter()
                .any(|text| persistence(text).is_some()))
        {
            content.insert(key.clone(), json!(persistence_mode == Some("always")));
        } else if let Some(default) = schema.get("default").filter(|v| !v.is_null()) {
            content.insert(key.clone(), default.clone());
        }
    }
    if form["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|key| !content.contains_key(key))
    {
        return json!({"action":"cancel"});
    }
    let mut result = json!({"action":"accept"});
    if form.is_object() {
        result["content"] = json!(content);
    }
    if let Some(mode) = persistence_mode {
        result["_meta"] = json!({"persist":mode});
    }
    result
}

pub(super) fn can_approve_mcp(params: &Value) -> bool {
    mcp_response(params, "accept")["action"] == "accept"
}

fn mcp_options(params: &Value) -> Vec<Value> {
    let mut options = vec![
        json!({"decision":"accept","label":"Allow once"}),
        json!({"decision":"decline","label":"Decline"}),
        json!({"decision":"cancel","label":"Cancel"}),
    ];
    for (decision, label) in [
        ("acceptForSession", "Allow for this session"),
        ("acceptAlways", "Always allow"),
    ] {
        let response = mcp_response(params, decision);
        let mode = field(&response["_meta"], "persist");
        let meta = &params["_meta"];
        let offered = meta["persist"].as_str().and_then(persistence) == Some(mode)
            || meta["persist"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|v| persistence(v) == Some(mode))
            || (decision == "acceptAlways" && meta["allowPersistentApproval"] == true)
            || response.get("content") != mcp_response(params, "accept").get("content");
        if response["action"] == "accept" && !mode.is_empty() && offered {
            options.push(json!({"decision":decision,"label":label}));
        }
    }
    options
}
