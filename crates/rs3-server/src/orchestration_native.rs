use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const RECORD_LIMIT: u64 = 1_048_576;
const MAX_BATCH: usize = 16;

fn native_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn fields(mut buffer: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut result = Vec::new();
    while !buffer.is_empty() {
        let key = varint(&mut buffer)?;
        let size = match key & 7 {
            0 => {
                varint(&mut buffer)?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(varint(&mut buffer)?).ok()?,
            5 => 4,
            _ => return None,
        };
        let (body, remaining) = buffer.split_at_checked(size)?;
        if key & 7 == 2 {
            result.push((key >> 3, body));
        }
        buffer = remaining;
    }
    Some(result)
}

fn field(raw: &[u8], key: u64) -> Option<&[u8]> {
    fields(raw)?
        .into_iter()
        .find(|(id, _)| *id == key)
        .map(|(_, value)| value)
}

fn string(raw: &[u8], key: u64) -> Option<&str> {
    std::str::from_utf8(field(raw, key)?).ok()
}

struct Child<'a> {
    id: &'a str,
    role: &'a str,
    prompt: &'a str,
}

fn children(raw: &[u8]) -> Option<Vec<Child<'_>>> {
    let invoke = fields(field(raw, 143)?)?;
    let specs: Vec<_> = invoke
        .iter()
        .filter(|(id, _)| *id == 9)
        .map(|(_, value)| *value)
        .collect();
    let results: Vec<_> = invoke
        .iter()
        .filter(|(id, _)| *id == 10)
        .map(|(_, value)| *value)
        .collect();
    if specs.len() != results.len() || results.len() > MAX_BATCH || results.is_empty() {
        return None;
    }
    specs
        .into_iter()
        .zip(results)
        .map(|(spec, result)| {
            let id = string(result, 1)?;
            native_id(id).then_some(Child {
                id,
                role: string(spec, 2).unwrap_or_default(),
                prompt: string(spec, 3).unwrap_or_default(),
            })
        })
        .collect()
}

fn managed_path(profile: &Path, parts: &[&str], file: bool) -> Option<PathBuf> {
    let mut path = profile.canonicalize().ok()?;
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let kind = path.symlink_metadata().ok()?.file_type();
        let expects_file = file && index + 1 == parts.len();
        if kind.is_symlink()
            || (expects_file && !kind.is_file())
            || (!expects_file && !kind.is_dir())
        {
            return None;
        }
    }
    (path.canonicalize().ok().as_ref() == Some(&path)).then_some(path)
}

fn managed_file(profile: &Path, parts: &[&str]) -> Option<PathBuf> {
    managed_path(profile, parts, true)
}

struct OwnedChild {
    id: String,
    role: String,
    prompt: String,
}

fn bounded_json(path: &Path) -> Option<Value> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(RECORD_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn detached(profile: &Path, session: &str, request: &str) -> Option<Vec<OwnedChild>> {
    let prefix = [
        "antigravity-acp",
        "brain",
        session,
        ".system_generated",
        "subagents",
    ];
    let folder = managed_path(profile, &prefix, false)?;
    let names = std::fs::read_dir(&folder)
        .ok()?
        .take(1025)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if names.len() > 1024 {
        return None;
    }
    let mut matching = Vec::new();
    let mut swarm = true;
    for name in names {
        let name = name.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(id) = name.strip_suffix(".json").filter(|id| native_id(id)) else {
            continue;
        };
        let inbox_parts = [
            "antigravity-acp",
            "brain",
            id,
            ".system_generated",
            "messages",
        ];
        let Some(inbox) = managed_path(profile, &inbox_parts, false) else {
            continue;
        };
        let messages = std::fs::read_dir(inbox)
            .ok()?
            .take(8193)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if messages.len() > 8192 {
            return None;
        }
        let mut launch = None;
        for message in messages {
            let name = message.file_name();
            let Some(name) = name
                .to_str()
                .filter(|name| name.ends_with(".json") && *name != "read.json")
            else {
                continue;
            };
            let mut parts = inbox_parts.to_vec();
            parts.push(name);
            let record = bounded_json(&managed_file(profile, &parts)?)?;
            let metadata = &record["sourceMetadata"]["tool"];
            let tool = &metadata["toolCall"];
            if record["sender"] == session
                && (metadata["conversationId"].is_null() || metadata["conversationId"] == session)
                && tool["id"] == request
                && matches!(tool["name"].as_str(), Some("invoke_subagent" | "swarm"))
            {
                launch = Some(record);
                break;
            }
        }
        let Some(launch) = launch else {
            continue;
        };
        let mut parts = prefix.to_vec();
        parts.push(name);
        let child = bounded_json(&managed_file(profile, &parts)?)?;
        if !child["conversationId"].is_null() && child["conversationId"] != id {
            return None;
        }
        let tool = &launch["sourceMetadata"]["tool"]["toolCall"];
        swarm &= tool["name"] == "swarm";
        let arguments: Value = tool["argumentsJson"]
            .as_str()
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default();
        let nested = list(&arguments, "Subagents").first().unwrap_or(&arguments);
        let role = child["subagentDescriptor"]["role"]
            .as_str()
            .or_else(|| nested["Role"].as_str())
            .unwrap_or_default();
        let prompt = if tool["name"] == "swarm" {
            launch["content"]
                .as_str()
                .or_else(|| arguments["brief"].as_str())
        } else {
            nested["Prompt"]
                .as_str()
                .or_else(|| launch["content"].as_str())
        };
        matching.push(OwnedChild {
            id: id.into(),
            role: role.into(),
            prompt: prompt.unwrap_or_default().into(),
        });
        if matching.len() > MAX_BATCH {
            return None;
        }
    }
    if matching.is_empty() || (matching.len() > 1 && !swarm) {
        return None;
    }
    matching.sort_by(|a, b| a.role.cmp(&b.role));
    Some(matching)
}

fn render(profile: &Path, children: &[Child<'_>]) -> Value {
    let cap = (512 * 1024 / children.len().max(1) as u64).min(256 * 1024);
    let response: Vec<_> = children.iter().map(|child| {
        let (steps,truncated) = transcript(profile,child,cap).map_or((None,false),|(steps,cut)|(Some(steps),cut));
        json!({"conversationId":child.id,"role":child.role,"prompt":child.prompt,"steps":steps,"truncated":truncated})
    }).collect();
    json!({"children":response})
}

fn planner_call_ids(conn: &Connection, index: i64) -> Result<Option<Vec<String>>, String> {
    let raw: Option<Vec<u8>> = conn.query_row(
        "SELECT step_payload FROM steps WHERE idx=?1 AND step_format=0 AND length(step_payload)<=?2",
        params![index, RECORD_LIMIT], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    Ok(raw.and_then(|raw| {
        let planner = field(&raw, 20)?;
        Some(
            fields(planner)?
                .into_iter()
                .filter(|(key, value)| *key == 7 && string(value, 2) == Some("invoke_subagent"))
                .filter_map(|(_, call)| string(call, 1).map(str::to_owned))
                .collect(),
        )
    }))
}

fn call_id(raw: &[u8]) -> Option<&str> {
    string(field(field(raw, 5)?, 4)?, 1)
}

const TOOL_TEXT_TRUNCATED: &str = "[Earlier output truncated]\n\n";
const TOOL_TEXT_LIMIT: usize = 8_000;

/// Keeps the tail of long tool text, as the TypeScript bounded tool payload does.
fn bound_tool_text(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= TOOL_TEXT_LIMIT {
        return text.to_owned();
    }
    format!(
        "{TOOL_TEXT_TRUNCATED}{}",
        String::from_utf16_lossy(&units[units.len() - TOOL_TEXT_LIMIT..])
    )
}

fn is_cut_tool_text(text: &str) -> bool {
    text.contains(TOOL_TEXT_TRUNCATED)
}

/// Batch title and prompt, as TypeScript describes launches for permission-prompt matching.
fn launch_text(children: &[Child<'_>]) -> (String, String) {
    if let [one] = children {
        return (bound_tool_text(one.role), bound_tool_text(one.prompt));
    }
    (
        children
            .iter()
            .map(|child| bound_tool_text(child.role))
            .collect::<Vec<_>>()
            .join(", "),
        children
            .iter()
            .map(|child| {
                format!(
                    "{}\n{}",
                    bound_tool_text(child.role),
                    bound_tool_text(child.prompt)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

fn same_launch(title: &Value, prompt: &Value, described: &(String, String)) -> bool {
    title.as_str() == Some(described.0.as_str()) && prompt.as_str() == Some(described.1.as_str())
}

fn lookup(
    conn: &Connection,
    session: &str,
    task: &Value,
    siblings: &[&Value],
) -> Result<Option<Vec<u8>>, String> {
    let native_task = required(&task["nativeTaskRef"], "nativeId")?;
    let planner_index = |id: &str| {
        id.rsplit_once(':').and_then(|(owner, index)| {
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            index
                .parse::<i64>()
                .ok()
                .map(|index| if owner == session { index } else { -1 })
        })
    };
    let planner = planner_index(native_task);
    if let Some(planner) = planner {
        if planner < 0 {
            return Ok(None);
        }
        let call_ids = match planner_call_ids(conn, planner)? {
            Some(ids) if ids.len() == 1 => ids,
            _ => return Ok(None),
        };
        // The record follows the planner step that issued the call.
        let mut stmt = conn
            .prepare(
                "SELECT length(step_payload), CASE WHEN length(step_payload)<=?1 THEN step_payload END
                 FROM steps WHERE step_type=127 AND step_format=0 AND idx>?2 ORDER BY idx",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = stmt
            .query(params![RECORD_LIMIT, planner])
            .map_err(|error| error.to_string())?;
        let mut bytes = 0u64;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let size: u64 = row.get(0).map_err(|error| error.to_string())?;
            let raw: Option<Vec<u8>> = row.get(1).map_err(|error| error.to_string())?;
            count += 1;
            bytes += size;
            if count > 200 || size > RECORD_LIMIT || bytes > 8 * RECORD_LIMIT {
                return Ok(None);
            }
            let Some(raw) = raw else {
                return Ok(None);
            };
            if call_id(&raw).is_some_and(|id| id == call_ids[0]) {
                return Ok(children(&raw).is_some().then_some(raw));
            }
        }
        return Ok(None);
    }

    let (rows, bytes, largest, other): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT count(*), coalesce(sum(length(step_payload)), 0), coalesce(max(length(step_payload)), 0), coalesce(sum(step_format != 0), 0)
             FROM steps WHERE step_type=127",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| error.to_string())?;
    let same_text =
        |sibling: &Value| sibling["title"] == task["title"] && sibling["prompt"] == task["prompt"];
    if siblings.iter().any(|sibling| same_text(sibling))
        || rows > 200
        || bytes > 8 * RECORD_LIMIT as i64
        || largest > RECORD_LIMIT as i64
        || other > 0
    {
        return Ok(None);
    }
    let mut claimed = Vec::new();
    for sibling in siblings {
        let id = sibling["nativeTaskRef"]["nativeId"]
            .as_str()
            .unwrap_or_default();
        // A sibling whose launch text is missing, or cut under the same roles, or whose planner step
        // is unreadable, cannot be ruled out.
        let Some(index) = planner_index(id) else {
            let title = sibling["title"].as_str();
            if title == Some("Antigravity subagent batch")
                || title.is_some_and(is_cut_tool_text)
                || (sibling["prompt"].as_str().is_some_and(is_cut_tool_text)
                    && (title.is_none() || sibling["title"] == task["title"]))
            {
                return Ok(None);
            }
            continue;
        };
        if index < 0 {
            continue;
        }
        let Some(ids) = planner_call_ids(conn, index)? else {
            return Ok(None);
        };
        if ids.is_empty() {
            return Ok(None);
        }
        claimed.extend(ids);
    }
    let mut stmt = conn
        .prepare("SELECT step_payload FROM steps WHERE step_type=127 ORDER BY idx")
        .map_err(|error| error.to_string())?;
    let mut rows = stmt.query([]).map_err(|error| error.to_string())?;
    let mut matched = None;
    let mut matches = 0;
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let raw: Vec<u8> = row.get(0).map_err(|error| error.to_string())?;
        // An unreadable record could be an identical launch, so uniqueness is unproven.
        let Some(found) = children(&raw) else {
            return Ok(None);
        };
        if call_id(&raw).is_some_and(|id| claimed.iter().any(|other| other == id)) {
            continue;
        }
        let described = launch_text(&found);
        if same_launch(&task["title"], &task["prompt"], &described) {
            matches += 1;
            matched = Some(raw);
        }
    }
    Ok(if matches == 1 { matched } else { None })
}

fn truncated(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn transcript(profile: &Path, child: &Child<'_>, cap: u64) -> Option<(Vec<Value>, bool)> {
    let path = managed_file(
        profile,
        &[
            "antigravity-acp",
            "brain",
            child.id,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
    )?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(cap);
    file.seek(SeekFrom::Start(start.saturating_sub(1))).ok()?;
    let mut reader = BufReader::new(file.take(cap + 1));
    if start > 0 {
        reader.read_until(b'\n', &mut Vec::new()).ok()?;
    }
    let mut steps = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let Ok(step) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(kind), Some(index)) = (step["type"].as_str(), step["step_index"].as_u64()) else {
            continue;
        };
        if index == 0
            && kind == "SYSTEM_MESSAGE"
            && !child.prompt.trim().is_empty()
            && step["content"]
                .as_str()
                .is_some_and(|text| text.contains(child.prompt.trim()))
        {
            continue;
        }
        let text = step["content"]
            .as_str()
            .or_else(|| step["error"].as_str())
            .map(|text| truncated(text, 4000));
        let tools: Vec<_> = list(&step, "tool_calls")
            .iter()
            .filter_map(|call| {
                let name = call["name"].as_str()?;
                let args = call.get("args").unwrap_or(&Value::Null);
                let input = args
                    .as_str()
                    .and_then(|json| serde_json::from_str::<Value>(json).ok())
                    .unwrap_or_else(|| args.clone());
                Some(json!({"name":name, "input":truncated(&input.to_string(), 1000)}))
            })
            .collect();
        steps.push(json!({"index":index, "type":kind, "status":step["status"].as_str(), "text":text, "toolCalls":tools}));
    }
    Some((steps, start > 0))
}

pub(crate) fn query(state: &AppState, input: &Value) -> Result<Value, String> {
    fn no_children() -> Value {
        json!({"children":[]})
    }
    let id = required(input, "threadId")?;
    let thread = state.db.thread_payload(id).ok_or("Thread not found")?;
    if thread["lineage"]["relationshipToParent"] != "subagent"
        || thread["creationSource"] != "provider"
        || thread["forkedFrom"]["type"] != "node"
    {
        return Ok(no_children());
    }
    let Some(parent) = thread["lineage"]["parentThreadId"].as_str() else {
        return Ok(no_children());
    };
    let parent = state
        .db
        .thread_projection(parent)
        .ok_or("Parent thread not found")?;
    let Some(task) = list(&parent, "subagents")
        .iter()
        .find(|task| task["id"] == thread["forkedFrom"]["nodeId"] && task["childThreadId"] == id)
    else {
        return Ok(no_children());
    };
    if task["driver"] != "antigravity"
        || task["origin"] != "provider_native"
        || task["nativeTaskRef"]["nativeId"].is_null()
    {
        return Ok(no_children());
    }
    let provider_thread = |run: &Value| {
        list(&parent, "providerThreads").iter().find(|thread| {
            thread["id"] == run["providerThreadId"]
                && thread["providerInstanceId"] == task["providerInstanceId"]
        })
    };
    let session_for = |task: &Value| {
        let run = list(&parent, "runs")
            .iter()
            .find(|run| run["id"] == task["runId"])?;
        let provider = provider_thread(run)?;
        list(&parent, "attempts")
            .iter()
            .find(|attempt| attempt["id"] == run["activeAttemptId"])
            .and_then(|attempt| attempt["nativeThreadId"].as_str())
            .or_else(|| provider["nativeThreadRef"]["nativeId"].as_str())
    };
    let Some(session) = session_for(task).filter(|session| native_id(session)) else {
        return Ok(no_children());
    };
    let instance = required(task, "providerInstanceId")?;
    let profile = state
        .t3_home
        .join("userdata/providers/antigravity")
        .join(format!("{:x}", Sha256::digest(instance.as_bytes())));
    if let Some(children) = task["nativeTaskRef"]["nativeId"]
        .as_str()
        .and_then(|request| detached(&profile, session, request))
    {
        let entries: Vec<_> = children
            .iter()
            .map(|child| Child {
                id: &child.id,
                role: &child.role,
                prompt: &child.prompt,
            })
            .collect();
        return Ok(render(&profile, &entries));
    }
    let db_file = format!("{session}.db");
    let Some(db) = managed_file(&profile, &["antigravity-acp", "conversations", &db_file]) else {
        return Ok(no_children());
    };
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    let siblings: Vec<_> = list(&parent, "subagents")
        .iter()
        .filter(|candidate| {
            candidate["id"] != task["id"]
                && candidate["driver"] == "antigravity"
                && candidate["origin"] == "provider_native"
                && candidate["providerInstanceId"] == task["providerInstanceId"]
                && session_for(candidate) == Some(session)
        })
        .collect();
    let Some(record) = lookup(&conn, session, task, &siblings)? else {
        return Ok(no_children());
    };
    let Some(children) = children(&record) else {
        return Ok(no_children());
    };
    Ok(render(&profile, &children))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_checks_field_lengths_and_varint_overflow() {
        assert_eq!(field(&[10, 2, b'o', b'k'], 1), Some(b"ok".as_slice()));
        assert!(fields(&[10, 3, b'o', b'k']).is_none());
        assert!(fields(&[0xff; 10]).is_none());
    }

    #[test]
    fn bounded_launch_text_keeps_the_tail_like_typescript() {
        let long = "a".repeat(8_010);
        let bounded = bound_tool_text(&long);
        assert!(bounded.starts_with(TOOL_TEXT_TRUNCATED));
        assert_eq!(
            bounded.encode_utf16().count(),
            TOOL_TEXT_TRUNCATED.len() + 8_000
        );
        assert_eq!(bound_tool_text("short"), "short");
        let batch = [
            Child {
                id: "a",
                role: "researcher",
                prompt: "one",
            },
            Child {
                id: "b",
                role: "writer",
                prompt: "two",
            },
        ];
        assert_eq!(
            launch_text(&batch),
            (
                "researcher, writer".to_owned(),
                "researcher\none\n\nwriter\ntwo".to_owned()
            )
        );
    }
}
