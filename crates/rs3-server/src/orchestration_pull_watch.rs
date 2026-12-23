use crate::db::Database;
use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

struct Change {
    snapshot: Value,
    watch: Value,
    ended: bool,
    wake: Option<(&'static str, &'static str)>,
}

fn read_changes(link: &Value, response: &Value, now: &str) -> Option<Change> {
    let head = required(response, "headRefOid").ok()?;
    let status = match response["state"].as_str()? {
        "OPEN" => "open",
        "CLOSED" => "closed",
        "MERGED" => "merged",
        _ => return None,
    };
    let checks = response["statusCheckRollup"].as_array()?;
    let mut failed = BTreeSet::new();
    let mut passed = BTreeSet::new();
    let mut pending = false;
    for check in checks {
        let name = check["name"].as_str().or_else(|| check["context"].as_str());
        let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
            continue;
        };
        match check["conclusion"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or(check["state"].as_str())
        {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => {
                passed.insert(name);
            }
            Some(
                "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"
                | "STARTUP_FAILURE" | "STALE",
            ) => {
                failed.insert(name);
            }
            _ => pending = true,
        }
    }
    let checks_state = if !failed.is_empty() {
        Some("failing")
    } else if pending {
        Some("pending")
    } else if !passed.is_empty() {
        Some("passing")
    } else {
        None
    };
    let mergeability = match response["mergeable"].as_str() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    };
    let snapshot = json!({
        "state":status,"title":required(response,"title").ok()?,
        "headBranch":required(response,"headRefName").ok()?,"baseBranch":required(response,"baseRefName").ok()?,
        "updatedAt":response["updatedAt"],"syncedAt":now,"isDraft":response["isDraft"] == true,
        "closedAt":response["closedAt"],"mergedAt":response["mergedAt"],"mergeability":mergeability,"checksState":checks_state,
    });
    let old = &link["watch"];
    let mut watch = old.clone();
    let initial = old["awaitingBaseline"] == "all";
    let same_head = old["headSha"] == head;
    let conflicting = mergeability == "conflicting";
    let all_passed = checks_state == Some("passing");
    let checks_end = old["until"] != "merged" && all_passed;
    let ended = status != "open" || checks_end;
    let old_failed: BTreeSet<_> = list(old, "failedChecks")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let new_failure = !failed.is_empty() && (!same_head || !failed.is_subset(&old_failed));
    let wake = if status == "merged" {
        Some(("completed", "Pull request merged"))
    } else if status == "closed" {
        Some(("completed", "Pull request closed"))
    } else if conflicting && (!same_head || old["conflicting"] != true) && !initial {
        Some(("failed", "Pull request has merge conflicts"))
    } else if new_failure && (!initial || old["checksPending"] == true) {
        Some(("failed", "Pull request checks failed"))
    } else if all_passed
        && (!same_head || old["passed"] != true)
        && (!initial || old["checksPending"] == true)
    {
        Some(("completed", "Pull request checks passed"))
    } else {
        None
    };
    watch["headSha"] = json!(head);
    watch["failedChecks"] = json!(failed);
    watch["passedChecks"] = json!(passed);
    watch["passed"] = json!(all_passed);
    watch["checksPending"] = json!(pending);
    watch["conflicting"] = json!(conflicting);
    watch.as_object_mut()?.remove("awaitingBaseline");
    Some(Change {
        snapshot,
        watch,
        ended,
        wake,
    })
}

async fn github(link: &Value) -> Option<Value> {
    if link["host"] != "github.com" {
        return None;
    }
    let repo = link["repository"].as_str()?;
    let (owner, name) = repo.split_once('/')?;
    let component = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    };
    if !component(owner) || !component(name) {
        return None;
    }
    let number = link["number"]
        .as_u64()
        .filter(|number| *number > 0)?
        .to_string();
    let mut command = tokio::process::Command::new("gh");
    command.args(["pr","view",&number,"--repo",&format!("github.com/{repo}"),"--json",
        "state,title,headRefName,headRefOid,baseRefName,isDraft,updatedAt,mergedAt,closedAt,mergeable,statusCheckRollup"])
        .env("GH_PROMPT_DISABLED","1").kill_on_drop(true).stderr(std::process::Stdio::null());
    use tokio::io::AsyncReadExt;
    command
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut output = child.stdout.take()?.take(2 * 1024 * 1024 + 1);
    let bytes = tokio::time::timeout(Duration::from_secs(12), async {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await.ok()?;
        if bytes.len() > 2 * 1024 * 1024 || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(bytes)
    })
    .await
    .ok()??;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn queued_wake_is_current(thread: &Value, message: &Value) -> bool {
    let source = &message["notification"]["source"];
    let stamp = &source["pullRequest"];
    if source["kind"] != "monitor" || !stamp.is_object() {
        return true;
    }
    list(thread, "pullRequests").iter().any(|link| {
        if link["source"] == "stack-dismissed"
            || !["host", "repository", "number"]
                .iter()
                .all(|key| link[*key] == stamp[*key])
        {
            return false;
        }
        let watch = if stamp["watchEnded"] == true {
            &link["endedWatch"]
        } else {
            &link["watch"]
        };
        watch["startedAt"] == stamp["watchStartedAt"]
            && (stamp["headSha"].is_null() || watch["headSha"] == stamp["headSha"])
    })
}

fn candidates(db: &Database) -> Result<Vec<(String, Value)>, String> {
    let conn = db.conn.lock().unwrap();
    let mut rows=conn.prepare(
        "SELECT t.thread_id,link.value
           FROM orchestration_v2_projection_threads t,json_each(t.payload_json,'$.pullRequests') link
          WHERE t.archived_at IS NULL AND t.deleted_at IS NULL
            AND json_type(link.value,'$.watch')='object' AND json_extract(link.value,'$.host')='github.com'"
    ).map_err(|error| error.to_string())?;
    let rows = rows
        .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| error.to_string())?;
    rows.map(|row| {
        let (id, raw) = row.map_err(|error| error.to_string())?;
        let link = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        Ok((id, link))
    })
    .collect()
}

fn apply(
    db: &Database,
    thread: &str,
    observed: &Value,
    change: Change,
    now: &str,
) -> Result<Option<i64>, String> {
    let sql = |error: rusqlite::Error| error.to_string();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let raw:Option<String>=tx.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
        [thread],|row|row.get(0)).optional().map_err(sql)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut row: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let Some(link) = row["pullRequests"].as_array_mut().and_then(|links| {
        links.iter_mut().find(|link| {
            ["host", "repository", "number", "watch"]
                .iter()
                .all(|key| link[*key] == observed[*key])
        })
    }) else {
        return Ok(None);
    };
    let mut snapshot = change.snapshot;
    snapshot["syncedAt"] = link["snapshot"]["syncedAt"].clone();
    if snapshot == link["snapshot"]
        && change.watch == link["watch"]
        && !change.ended
        && change.wake.is_none()
    {
        return Ok(None);
    }
    snapshot["syncedAt"] = json!(now);
    link["snapshot"] = snapshot;
    if change.ended {
        link.as_object_mut().unwrap().remove("watch");
        link["endedWatch"] = change.watch.clone();
    } else {
        link["watch"] = change.watch.clone();
    }
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET payload_json=?2 WHERE thread_id=?1",
        params![thread, row.to_string()],
    )
    .map_err(sql)?;
    let mut seq =
        Database::append_thread_event(&tx, thread, "thread.pull-request-synced", "", now, &row)
            .map_err(sql)?;
    if let Some((outcome, summary)) = change.wake {
        let id = format!("message:rs3:pull-request:{}", uuid::Uuid::new_v4());
        let text = format!(
            "{summary} for {}/{} #{}.",
            required(observed, "host")?,
            required(observed, "repository")?,
            observed["number"]
        );
        let input = json!({"text":text,"creationSource":"server","createdBy":"system","attachments":[],
            "notification":{"source":{"kind":"monitor","pullRequest":{"host":observed["host"],"repository":observed["repository"],
                "number":observed["number"],"watchStartedAt":change.watch["startedAt"],"headSha":change.watch["headSha"],"watchEnded":change.ended}},
                 "outcome":outcome,"summary":summary}});
        seq = Database::insert_user_turn(&tx, &row, thread, &id, &input, "", "queued", now)?.0;
    }
    tx.commit().map_err(sql)?;
    Ok(Some(seq))
}

pub(crate) fn start(state: &Arc<AppState>) {
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(60));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            let targets = candidates(&state.db).unwrap_or_default();
            for (thread, link) in targets {
                let Some(response) = github(&link).await else {
                    continue;
                };
                let now = crate::threads::now();
                let Some(change) = read_changes(&link, &response, &now) else {
                    continue;
                };
                if let Ok(Some(sequence)) = apply(&state.db, &thread, &link, change, &now) {
                    crate::threads::publish_shell(&state, &thread, sequence);
                    crate::threads::publish_thread(&state, &thread);
                    let _ = crate::orchestration_runs::activate_queued(&state, &thread);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_a_polled_result_after_the_watch_changes() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        let old = json!({"host":"github.com","repository":"org/repo","number":1,"watch":{"startedAt":now,"headSha":"a"}});
        let mut current = old.clone();
        current["watch"]["headSha"] = json!("b");
        db.create_thread(&json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now,"pullRequests":[current]}),"create",now).unwrap();
        let candidate = candidates(&db).unwrap();
        assert_eq!(candidate[0].1, current);
        let change = Change {
            snapshot: json!({"state":"merged"}),
            watch: old["watch"].clone(),
            ended: true,
            wake: Some(("completed", "Pull request merged")),
        };
        assert_eq!(apply(&db, "t", &old, change, now).unwrap(), None);
        assert!(list(&db.thread_projection("t").unwrap(), "runs").is_empty());
        let change = Change {
            snapshot: json!({"state":"merged"}),
            watch: current["watch"].clone(),
            ended: true,
            wake: Some(("completed", "Pull request merged")),
        };
        assert!(apply(&db, "t", &current, change, now).unwrap().is_some());
        let projection = db.thread_projection("t").unwrap();
        assert_eq!(projection["runs"][0]["status"], "queued");
        assert!(queued_wake_is_current(
            &projection["thread"],
            &projection["messages"][0]
        ));
    }

    #[test]
    fn baseline_is_quiet_and_a_later_failure_wakes_once() {
        let now = "2026-01-01T10:00:00Z";
        let mut link = json!({"watch":{"startedAt":now,"awaitingBaseline":"all"}});
        let mut response = json!({"state":"OPEN","title":"Test","headRefName":"topic","baseRefName":"main","headRefOid":"a",
            "statusCheckRollup":[{"name":"test","conclusion":"FAILURE"}]});
        let first = read_changes(&link, &response, now).unwrap();
        assert!(first.wake.is_none());
        link["watch"] = first.watch;
        response["headRefOid"] = json!("b");
        let failure = read_changes(&link, &response, now).unwrap();
        assert_eq!(failure.wake, Some(("failed", "Pull request checks failed")));
        link["watch"] = failure.watch;
        assert!(read_changes(&link, &response, now).unwrap().wake.is_none());
        response["statusCheckRollup"][0]["conclusion"] = json!("SUCCESS");
        let passed = read_changes(&link, &response, now).unwrap();
        assert!(passed.ended && passed.wake.is_some());
    }
}
