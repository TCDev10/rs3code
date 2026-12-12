use crate::db::Database;
use crate::orchestration::required;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

fn copy_field(dest: &mut Value, source: &Value, key: &str) {
    if let Some(value) = source.get(key) {
        dest[key] = value.clone();
    }
}

fn clear(thread: &mut Value, keys: &[&str]) {
    for key in keys {
        thread[*key] = Value::Null;
    }
}

fn snooze(thread: &mut Value, until: &Value, now: &Value) {
    thread["snoozedUntil"] = until.clone();
    thread["snoozedAt"] = now.clone();
    if thread["limitRecovery"].is_object() {
        thread["limitRecovery"]["snooze"] = json!(false);
    }
}

fn unsnooze(thread: &mut Value, when: &Value) {
    if !thread["snoozedUntil"].is_null() {
        thread["lastSnoozeWakeAt"] = when.clone();
    }
    clear(thread, &["snoozedUntil", "snoozedAt"]);
}

fn update_issue(thread: &mut Value, cmd: &Value, now: &Value, link: bool) {
    let host = cmd["host"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let scope = cmd["scope"].as_str().unwrap_or_default().trim();
    let key = cmd["key"].as_str().unwrap_or_default().trim();
    let mut issues = thread["issues"].as_array().cloned().unwrap_or_default();
    let same = |issue: &Value| {
        issue["tracker"] == cmd["tracker"]
            && issue["host"] == host
            && issue["scope"] == scope
            && issue["key"] == key
    };
    let found = issues.iter().position(same);
    if link {
        if found.is_some() {
            return;
        }
        issues.push(json!({
            "tracker":cmd["tracker"], "host":host, "scope":scope, "key":key, "projectId":cmd["projectId"],
            "url":cmd["url"], "displayKey":cmd["displayKey"], "title":cmd["title"], "source":cmd["source"],
            "linkedAt":now,
        }));
    } else if let Some(index) = found {
        issues.remove(index);
    } else {
        return;
    }
    thread["issues"] = json!(issues);
    thread["updatedAt"] = now.clone();
}

fn pr_key(value: &Value) -> (String, String, Option<u64>) {
    (
        value["host"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
        value["repository"]
            .as_str()
            .unwrap_or_default()
            .trim_matches('/')
            .trim_end_matches(".git")
            .to_ascii_lowercase(),
        value["number"].as_u64(),
    )
}

fn update_pr(thread: &mut Value, cmd: &Value, now: &Value) -> Result<(), String> {
    let kind = required(cmd, "type")?;
    if kind == "thread.pull-request.sync" {
        if cmd["projectId"] != thread["projectId"]
            || [
                "branch",
                "worktreePath",
                "linkedPullRequest",
                "branchPullRequest",
            ]
            .iter()
            .any(|key| cmd["expected"][*key] != thread[*key])
        {
            return Ok(());
        }
        copy_field(thread, cmd, "branchPullRequest");
        copy_field(thread, cmd, "linkedPullRequest");
        return Ok(());
    }

    let mut links = thread["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let key = pr_key(cmd);
    if key.0.is_empty() || key.1.is_empty() || key.2.is_none_or(|number| number == 0) {
        return Err("Invalid pull request key".into());
    }
    let position = links.iter().position(|link| pr_key(link) == key);
    let new_link = |input: &Value| -> Result<Value, String> {
        let url = required(input, "url")?;
        let source = required(input, "source")?;
        let mut link = json!({
            "host":key.0,"repository":key.1,"number":key.2,"source":source,
            "url":url,"linkedAt":now,"stack":null,"snapshot":null,
        });
        copy_field(&mut link, input, "repositoryWebUrl");
        Ok(link)
    };
    match kind {
        "thread.pull-request.link" => {
            if let Some(position) = position {
                if links[position]["source"] != "stack-dismissed"
                    || matches!(cmd["source"].as_str(), Some("stack" | "stack-dismissed"))
                {
                    return Ok(());
                }
                copy_field(&mut links[position], cmd, "source");
                copy_field(&mut links[position], cmd, "url");
                copy_field(&mut links[position], cmd, "repositoryWebUrl");
            } else {
                if links
                    .iter()
                    .any(|link| link["source"] != "stack-dismissed" && link["url"] == cmd["url"])
                {
                    return Ok(());
                }
                links.push(new_link(cmd)?);
            }
        }
        "thread.pull-request.unlink" => {
            let Some(position) = position else {
                return Ok(());
            };
            let mut link = links.remove(position);
            if pr_key(&thread["branchPullRequest"]) == key
                || link["source"] == "stack"
                || !link["stack"].is_null()
            {
                link["source"] = json!("stack-dismissed");
                if let Some(link) = link.as_object_mut() {
                    link.remove("watch");
                }
                links.insert(position, link);
            }
            if pr_key(&thread["linkedPullRequest"]) == key {
                thread["linkedPullRequest"] = Value::Null;
            }
        }
        "thread.pull-request-link.sync" => {
            let Some(position) = position else {
                return Ok(());
            };
            for field in ["url", "snapshot", "stack"] {
                copy_field(&mut links[position], cmd, field);
            }
        }
        "thread.pull-request.watch" => {
            let watch = cmd["watching"].as_bool().ok_or("watching is required")?;
            let position = match position {
                Some(index) => index,
                None if watch && cmd["link"].is_object() => {
                    links.push(new_link(&cmd["link"])?);
                    links.len() - 1
                }
                None => return Ok(()),
            };
            let link = &mut links[position];
            if watch {
                if link["watch"].is_null() {
                    if cmd
                        .get("expectedEndedWatch")
                        .is_some_and(|expected| *expected != link["endedWatch"]["startedAt"])
                    {
                        return Ok(());
                    }
                    link["watch"] = if link["endedWatch"].is_object() {
                        link["endedWatch"].clone()
                    } else {
                        json!({
                            "startedAt":now, "headSha":null, "failedChecks":[], "passedChecks":[],
                            "passed":false, "remarksThrough":now, "remarkIds":[], "conflicting":false,
                            "wakes":0, "awaitingBaseline":"all",
                        })
                    };
                    link["watch"]["startedAt"] = now.clone();
                }
                if cmd["until"] == "merged" {
                    link["watch"]["until"] = json!("merged");
                }
                if cmd["until"] == "checks" {
                    link["watch"].as_object_mut().unwrap().remove("until");
                }
                copy_field(&mut link["watch"], cmd, "checksPending");
            } else if let Some(watch) = link
                .as_object_mut()
                .and_then(|object| object.remove("watch"))
            {
                link["endedWatch"] = watch;
            }
        }
        _ => return Err("Invalid pull request command".into()),
    }
    thread["pullRequests"] = json!(links);
    if kind != "thread.pull-request-link.sync" {
        thread["updatedAt"] = now.clone();
    }
    Ok(())
}

fn metadata(thread: &mut Value, cmd: &Value, now: &Value) -> Result<(), String> {
    for (expected, actual) in [
        ("expectedWorktreePath", "worktreePath"),
        ("expectedBranch", "branch"),
    ] {
        if cmd
            .get(expected)
            .is_some_and(|value| *value != thread[actual])
        {
            return Err("Thread workspace changed".into());
        }
    }
    let old_recovery = thread["limitRecovery"].clone();
    let old_snooze = thread["snoozedUntil"].clone();
    for field in [
        "title",
        "branch",
        "worktreePath",
        "linkedPullRequest",
        "limitRecovery",
    ] {
        copy_field(thread, cmd, field);
    }
    if cmd.get("title").is_some() {
        thread["titleRenamed"] = json!(true);
    }
    if cmd["regenerateTitle"] == true {
        thread["titleRegeneration"] = json!({"requestId":cmd["commandId"], "startedAt":now});
    } else if cmd["regenerateTitle"] == false || cmd.get("title").is_some() {
        thread["titleRegeneration"] = Value::Null;
    }
    if cmd.get("limitRecovery").is_some() {
        if thread["limitRecovery"].is_object() {
            let recovery = &mut thread["limitRecovery"];
            let same = recovery["runId"] == old_recovery["runId"]
                && recovery["resetAt"] == old_recovery["resetAt"];
            for key in ["snooze", "autoResume"] {
                if recovery.get(key).is_none() {
                    recovery[key] = json!(same && old_recovery[key] == true);
                }
            }
            recovery["requestId"] = cmd["commandId"].clone();
        }
        let reset = thread["limitRecovery"]["resetAt"].clone();
        if thread["limitRecovery"]["snooze"] == true && reset.as_str() > now.as_str() {
            thread["snoozedUntil"] = reset;
            thread["snoozedAt"] = now.clone();
        } else if old_recovery["snooze"] == true
            && !old_snooze.is_null()
            && old_recovery["resetAt"] == old_snooze
        {
            unsnooze(thread, now);
        }
    }
    thread["updatedAt"] = now.clone();
    Ok(())
}

fn record_open(previous: &Value, query: Option<&str>, now: &str) -> Value {
    let time = chrono::DateTime::parse_from_rfc3339(now)
        .map(|time| time.timestamp_millis())
        .unwrap_or_default();
    let opened = previous["openedAt"].as_i64().unwrap_or(time).max(time);
    let scored = previous["scoredAt"]
        .as_i64()
        .or_else(|| previous["openedAt"].as_i64());
    let mut picks = crate::orchestration::list(previous, "picks").to_vec();
    picks.retain(|pick| {
        pick["at"]
            .as_i64()
            .is_some_and(|at| time.saturating_sub(at) <= 21 * 86_400_000)
    });
    if let Some(query) = query {
        let query = query
            .trim_matches('"')
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let query: String = query.chars().take(32).collect();
        if !query.trim().is_empty() {
            picks.retain(|pick| pick["query"] != query);
            picks.insert(0, json!({"query":query, "at":time}));
            picks.truncate(3);
        }
    }
    let old_score = previous["score"].as_f64().unwrap_or(0.0);
    let (score, scored_at) = match scored {
        Some(at) if time.saturating_sub(at) < 600_000 => (old_score, at),
        Some(at) => (
            old_score * 2_f64.powf(-((time - at) as f64) / (14.0 * 86_400_000.0)) + 1.0,
            time,
        ),
        None => (1.0, time),
    };
    let mut result = json!({"openedAt":opened, "score":score, "picks":picks});
    if opened != scored_at {
        result["scoredAt"] = json!(scored_at);
    }
    result
}

fn apply_metadata(
    thread: &mut Value,
    cmd: &Value,
    now: &str,
    unread_at: Option<Value>,
) -> Result<&'static str, String> {
    let now = json!(now);
    let touch = |thread: &mut Value| {
        thread["updatedAt"] = now.clone();
    };
    let event = match required(cmd, "type")? {
        "thread.archive" => {
            thread["archivedAt"] = now.clone();
            if !thread["guestShare"].is_null() {
                thread["guestShare"] = Value::Null;
            }
            touch(thread);
            "thread.archived"
        }
        "thread.unarchive" => {
            thread["archivedAt"] = Value::Null;
            touch(thread);
            "thread.unarchived"
        }
        "thread.delete" => {
            thread["deletedAt"] = now.clone();
            touch(thread);
            "thread.deleted"
        }
        "thread.visit" => {
            let visited = chrono::DateTime::parse_from_rfc3339(required(cmd, "visitedAt")?)
                .map_err(|_| "Invalid visit timestamp")?
                .timestamp_millis();
            let previous = thread["lastVisitedAt"]
                .as_str()
                .and_then(|last| chrono::DateTime::parse_from_rfc3339(last).ok());
            if previous.is_none_or(|last| visited > last.timestamp_millis()) {
                thread["lastVisitedAt"] = json!(crate::auth::iso(visited));
            }
            if cmd["opened"] == true {
                thread["opens"] = record_open(
                    &thread["opens"],
                    cmd["searchQuery"].as_str(),
                    now.as_str().unwrap(),
                );
            }
            "thread.visit-recorded"
        }
        "thread.mark-unread" => {
            thread["lastVisitedAt"] = unread_at.unwrap_or(Value::Null);
            if thread["snoozedUntil"]
                .as_str()
                .is_some_and(|until| Some(until) <= now.as_str())
            {
                let expired = thread["snoozedUntil"].clone();
                unsnooze(thread, &expired);
            }
            "thread.marked-unread"
        }
        "thread.snooze" => {
            required(cmd, "snoozedUntil")?;
            snooze(thread, &cmd["snoozedUntil"], &now);
            touch(thread);
            "thread.snoozed"
        }
        "thread.unsnooze" => {
            if !thread["snoozedUntil"].is_null() {
                touch(thread);
            }
            unsnooze(thread, &now);
            "thread.unsnoozed"
        }
        "thread.auto-settle.set" => {
            let enabled = cmd["enabled"].as_bool().ok_or("enabled is required")?;
            if enabled != thread["autoSettleDisabledAt"].is_null() {
                thread["autoSettleDisabledAt"] = if enabled { Value::Null } else { now.clone() };
                touch(thread);
            }
            "thread.auto-settle-set"
        }
        "thread.settle" | "thread.auto-settle" => {
            if cmd["type"] == "thread.auto-settle"
                && (!thread["settledOverride"].is_null()
                    || thread["updatedAt"].as_str() > Some(required(cmd, "snapshotAt")?))
            {
                return Err("Thread changed before automatic settlement".into());
            }
            let already = thread["settledOverride"] == "settled"
                && !thread["settledAt"].is_null()
                && thread["pinnedAt"].is_null();
            if !already || !thread["snoozedUntil"].is_null() {
                touch(thread);
            }
            thread["settledOverride"] = json!("settled");
            if !already {
                thread["settledAt"] = cmd.get("settledAt").unwrap_or(&now).clone();
            }
            clear(
                thread,
                &[
                    "unsettledAt",
                    "pinnedAt",
                    "pinOrderKey",
                    "activeOrderKey",
                    "activeOrderAt",
                    "snoozedUntil",
                    "snoozedAt",
                ],
            );
            if thread["limitRecovery"].is_object() {
                thread["limitRecovery"]["snooze"] = json!(false);
                thread["limitRecovery"]["autoResume"] = json!(false);
            }
            if let Some(links) = thread["pullRequests"].as_array_mut() {
                for link in links {
                    if let Some(link) = link.as_object_mut() {
                        link.remove("watch");
                    }
                }
            }
            "thread.settled"
        }
        "thread.unsettle" => {
            if thread["settledOverride"] != "active" {
                touch(thread);
                thread["unsettledAt"] = cmd.get("restoreUnsettledAt").unwrap_or(&now).clone();
            }
            thread["settledOverride"] = json!("active");
            thread["settledAt"] = Value::Null;
            "thread.unsettled"
        }
        "thread.pin" => {
            if thread["pinnedAt"].is_null() {
                thread["pinnedAt"] = now.clone();
                if let Some(key) = cmd.get("orderKey") {
                    thread["pinOrderKey"] = key.clone();
                }
                touch(thread);
            }
            if thread["settledOverride"] == "settled" {
                thread["settledOverride"] = json!("active");
                thread["settledAt"] = Value::Null;
                thread["unsettledAt"] = now.clone();
                touch(thread);
            }
            if !thread["snoozedUntil"].is_null() {
                touch(thread);
            }
            unsnooze(thread, &now);
            "thread.pinned"
        }
        "thread.unpin" => {
            if !thread["pinnedAt"].is_null() {
                touch(thread);
            }
            clear(thread, &["pinnedAt", "pinOrderKey"]);
            "thread.unpinned"
        }
        "thread.pin.reorder" => {
            required(cmd, "orderKey")?;
            if thread["pinOrderKey"] != cmd["orderKey"] {
                touch(thread);
            }
            thread["pinOrderKey"] = cmd["orderKey"].clone();
            "thread.pin-reordered"
        }
        "thread.active.reorder" => {
            required(cmd, "orderKey")?;
            thread["activeOrderKey"] = cmd["orderKey"].clone();
            thread["activeOrderAt"] = now;
            "thread.active-reordered"
        }
        "thread.tag.set" => {
            let tag = required(cmd, "tag")?;
            let tagged = cmd["tagged"].as_bool().ok_or("tagged is required")?;
            let mut tags = thread["tags"].as_array().cloned().unwrap_or_default();
            if tagged {
                if !tags.contains(&json!(tag)) {
                    tags.push(json!(tag));
                }
            } else {
                tags.retain(|candidate| candidate != tag);
            }
            thread["tags"] = json!(tags);
            "thread.tags-updated"
        }
        "thread.group.set" => {
            if cmd
                .get("expectedGroup")
                .is_some_and(|expected| *expected != thread["group"])
            {
                return Err("Thread group changed".into());
            }
            let group = cmd.get("group").ok_or("group is required")?;
            thread["group"] = group.clone();
            "thread.tags-updated"
        }
        "thread.tool-overrides.set" => {
            let overrides = cmd
                .get("toolOverrides")
                .ok_or("toolOverrides is required")?;
            thread["toolOverrides"] = overrides.clone();
            "thread.tool-overrides-updated"
        }
        "thread.metadata.update" => {
            metadata(thread, cmd, &now)?;
            "thread.metadata-updated"
        }
        "thread.title.regeneration.complete" => {
            if thread["titleRegeneration"]["requestId"] == cmd["requestId"]
                && !cmd["requestId"].is_null()
            {
                if let Some(title) = cmd.get("title") {
                    thread["title"] = title.clone();
                    thread["titleRenamed"] = json!(false);
                }
                if let Some(outcome) = cmd.get("outcome") {
                    let mut outcome = outcome.clone();
                    outcome["requestId"] = cmd["requestId"].clone();
                    outcome["completedAt"] = now.clone();
                    thread["lastTitleRegeneration"] = outcome;
                }
                thread["titleRegeneration"] = Value::Null;
                touch(thread);
            }
            "thread.metadata-updated"
        }
        "thread.runtime-mode.set" => {
            required(cmd, "runtimeMode")?;
            copy_field(thread, cmd, "runtimeMode");
            touch(thread);
            "thread.runtime-mode-updated"
        }
        "thread.interaction-mode.set" => {
            required(cmd, "interactionMode")?;
            copy_field(thread, cmd, "interactionMode");
            touch(thread);
            "thread.interaction-mode-updated"
        }
        "thread.model-selection.set" | "provider.switch" => {
            let provider = required(&cmd["modelSelection"], "instanceId")?;
            let switched =
                thread["providerInstanceId"] != provider || cmd["type"] == "provider.switch";
            thread["providerInstanceId"] = json!(provider);
            copy_field(thread, cmd, "modelSelection");
            if switched {
                thread["activeProviderThreadId"] = Value::Null;
            }
            touch(thread);
            if switched {
                "thread.provider-switched"
            } else {
                "thread.model-selection-updated"
            }
        }
        "thread.pull-request.link"
        | "thread.pull-request.unlink"
        | "thread.pull-request.watch"
        | "thread.pull-request.sync"
        | "thread.pull-request-link.sync" => {
            update_pr(thread, cmd, &now)?;
            if cmd["type"] == "thread.pull-request-link.sync" {
                "thread.pull-request-link-updated"
            } else {
                "thread.pull-request-synced"
            }
        }
        "thread.guest-share.close" => {
            if !thread["guestShare"].is_null() {
                thread["guestShare"] = Value::Null;
                touch(thread);
            }
            "thread.guest-share-updated"
        }
        "thread.guest-message.dismiss" => {
            let id = required(cmd, "guestMessageId")?;
            let messages = thread["guestShare"]["messages"]
                .as_array_mut()
                .ok_or("Thread has no guest link")?;
            let message = messages
                .iter_mut()
                .find(|message| message["id"] == id && message["status"] == "pending")
                .ok_or("Guest message is no longer pending")?;
            message["status"] = json!("dismissed");
            if let Some(message) = message.as_object_mut() {
                message.remove("attachments");
            }
            let mut retained = 0;
            messages.reverse();
            messages.retain(|message| {
                if message["status"] == "pending" {
                    return true;
                }
                retained += 1;
                retained <= 20
            });
            messages.reverse();
            touch(thread);
            "thread.guest-share-updated"
        }
        "thread.issue.link" | "thread.issue.unlink" => {
            update_issue(thread, cmd, &now, cmd["type"] == "thread.issue.link");
            "thread.issue-synced"
        }
        _ => return Err("Command has no Rust handler".into()),
    };
    Ok(event)
}

pub(crate) fn sequence(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events WHERE aggregate_kind = 'project' OR (aggregate_kind = 'thread' AND application_event_version = 2)", [], |row| row.get(0))
}

pub(crate) fn lookup_receipt(
    conn: &Connection,
    command: &str,
    kind: &str,
    thread: &str,
) -> Result<Option<i64>, String> {
    let receipt: Option<(String, String, i64, String)> = conn.query_row(
        "SELECT command_type, thread_id, result_sequence, status FROM orchestration_v2_command_receipts WHERE command_id = ?1",
        [command], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional().map_err(sql)?;
    match receipt {
        Some((prior_kind, prior_thread, sequence, status)) => {
            if prior_kind != kind || prior_thread != thread || status != "accepted" {
                return Err("Command ID already in use".into());
            }
            Ok(Some(sequence))
        }
        None => Ok(None),
    }
}

pub(crate) fn receipt(
    conn: &Connection,
    command: &str,
    kind: &str,
    thread: &str,
    now: &str,
    sequence: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO orchestration_v2_command_receipts (command_id, thread_id, command_type, accepted_at, result_sequence, status)
         VALUES (?1, ?2, ?3, ?4, ?5, 'accepted')",
        params![command, thread, kind, now, sequence],
    ).map_err(sql)?;
    Ok(())
}

impl Database {
    pub fn thread_command(&self, cmd: &Value, now: &str) -> Result<i64, String> {
        let kind = required(cmd, "type")?;
        let id = required(cmd, "threadId")?;
        let command = required(cmd, "commandId")?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql)?;
        if let Some(sequence) = lookup_receipt(&tx, command, kind, id)? {
            return Ok(sequence);
        }
        let raw: String = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            [id], |row| row.get(0),
        ).optional().map_err(sql)?.ok_or("Thread not found")?;
        let original: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let mut thread = original.clone();
        let mut ignored = false;
        if cmd["expectedEmpty"] == true || (kind == "thread.delete" && cmd["onlyIfUnused"] == true)
        {
            let used: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1)
                    OR EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE thread_id = ?1)",
                [id], |row| row.get(0),
            ).map_err(sql)?;
            if used && cmd["expectedEmpty"] == true {
                return Err("Thread is no longer empty".into());
            }
            ignored = used;
        }
        if let Some(expected) = cmd["expectedLatestRunId"].as_str() {
            let latest: Option<String> = tx.query_row(
                "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                [id], |row| row.get(0),
            ).optional().map_err(sql)?;
            if latest.as_deref() != Some(expected) {
                return Err("Thread has a newer run".into());
            }
        }
        if kind == "thread.snooze" {
            let time = chrono::DateTime::parse_from_rfc3339(required(cmd, "snoozedUntil")?)
                .map_err(|_| "Invalid snooze timestamp")?;
            let current =
                chrono::DateTime::parse_from_rfc3339(now).map_err(|_| "Invalid server time")?;
            if time <= current {
                return Err("Snooze wake time must be in the future".into());
            }
            let blocked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id=?1 AND status='pending' AND kind!='user_input')
                 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_messages m ON m.message_id=json_extract(r.payload_json,'$.userMessageId')
                     WHERE r.thread_id=?1 AND r.status='queued' AND json_extract(m.payload_json,'$.notification') IS NULL
                     AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
                     AND json_extract(m.payload_json,'$.scheduledTaskId') IS NULL)",
                [id],|row| row.get(0),
            ).map_err(sql)?;
            if blocked {
                return Err("Thread has a pending approval or queued run".into());
            }
        }
        let unread_at = if kind == "thread.mark-unread" {
            tx.query_row(
                "SELECT MAX(completed_at) FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
                [id], |row| row.get::<_, Option<String>>(0),
            ).map_err(sql)?.and_then(|date| chrono::DateTime::parse_from_rfc3339(&date).ok())
                .map(|date| json!(crate::auth::iso(date.timestamp_millis().saturating_sub(1))))
        } else {
            None
        };
        if kind == "thread.mark-unread" && unread_at.is_none() {
            return Err("Thread has no completed run to mark unread".into());
        }
        let event = if ignored {
            "thread.deleted"
        } else {
            apply_metadata(&mut thread, cmd, now, unread_at)?
        };
        let sequence = if thread != original {
            tx.execute(
                "UPDATE orchestration_v2_projection_threads SET title = ?2, updated_at = ?3, archived_at = ?4,
                    deleted_at = ?5, runtime_mode = ?6, interaction_mode = ?7, provider_instance_id = ?8,
                    active_provider_thread_id = CASE WHEN ?9 THEN NULL ELSE active_provider_thread_id END,
                    payload_json = ?10 WHERE thread_id = ?1",
                params![id, thread["title"].as_str(), thread["updatedAt"].as_str(), thread["archivedAt"].as_str(),
                    thread["deletedAt"].as_str(), thread["runtimeMode"].as_str(), thread["interactionMode"].as_str(),
                    thread["providerInstanceId"].as_str(), event == "thread.provider-switched", thread.to_string()],
            ).map_err(sql)?;
            let payload = match event {
                "thread.visit-recorded" => {
                    let mut payload = json!({"lastVisitedAt":thread["lastVisitedAt"]});
                    copy_field(&mut payload, &thread, "opens");
                    payload
                }
                "thread.pull-request-link-updated" => {
                    crate::orchestration::list(&thread, "pullRequests")
                        .iter()
                        .find(|link| pr_key(link) == pr_key(cmd))
                        .cloned()
                        .ok_or("Pull request not found")?
                }
                _ => thread,
            };
            Database::append_thread_event(&tx, id, event, command, now, &payload).map_err(sql)?
        } else {
            sequence(&tx).map_err(sql)?
        };
        receipt(&tx, command, kind, id, now, sequence)?;
        tx.commit().map_err(sql)?;
        Ok(sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_promotes_settled_thread_and_clears_snooze() {
        let mut thread = json!({"id":"thread", "settledOverride":"settled","settledAt":"then","snoozedUntil":"later"});
        let event = apply_metadata(
            &mut thread,
            &json!({"type":"thread.pin","orderKey":"key"}),
            "now",
            None,
        )
        .unwrap();
        assert_eq!(event, "thread.pinned");
        assert_eq!(thread["settledOverride"], "active");
        assert_eq!(thread["pinnedAt"], "now");
        assert_eq!(thread["pinOrderKey"], "key");
        assert_eq!(thread["lastSnoozeWakeAt"], "now");
        assert!(thread["settledAt"].is_null() && thread["snoozedUntil"].is_null());
    }

    #[test]
    fn metadata_checks_workspace_and_preserves_receipt_sequence() {
        let db = Database::open_in_memory();
        db.create_thread(&json!({"id":"thread","projectId":"project","title":"Old","providerInstanceId":"codex",
            "runtimeMode":"full-access","interactionMode":"default","updatedAt":"2026-01-01","branch":"main"}), "create", "2026-01-01").unwrap();
        let bad = json!({"type":"thread.metadata.update","commandId":"bad","threadId":"thread","title":"New","expectedBranch":"other"});
        assert!(db.thread_command(&bad, "2026-01-02").is_err());
        let good = json!({"type":"thread.metadata.update","commandId":"good","threadId":"thread","title":"New",
            "expectedBranch":"main","branch":"topic"});
        let sequence = db.thread_command(&good, "2026-01-02").unwrap();
        assert_eq!(db.thread_command(&good, "2026-01-03").unwrap(), sequence);
        let thread = db.thread_payload("thread").unwrap();
        assert_eq!(thread["title"], "New");
        assert_eq!(thread["branch"], "topic");
        assert_eq!(thread["updatedAt"], "2026-01-02");
    }
}
