use crate::orchestration::list;
use crate::orchestration_commands::{epoch, pending_guest};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

static SETTLEMENT_WAKE: LazyLock<Arc<tokio::sync::Notify>> =
    LazyLock::new(|| Arc::new(tokio::sync::Notify::new()));

pub(crate) fn wake() {
    SETTLEMENT_WAKE.notify_one();
}

fn setting<'a>(settings: &'a Value, thread: &Value, key: &str) -> &'a Value {
    let project = thread["projectId"].as_str().unwrap_or_default();
    settings["projectSettingsOverrides"][project]
        .get(key)
        .unwrap_or(&settings[key])
}

const QUEUED_TURN_START_GRACE_MS: i64 = 120_000;
const QUIET_AFTER_MS: i64 = 30 * 60_000;
const QUIET_SYNC_INTERVAL_MS: i64 = 15 * 60_000;
const MAX_SWEEP_SLEEP_MS: i64 = 60_000;
const MIN_SWEEP_SLEEP_MS: i64 = 1_000;

fn has_queued_turn_start(thread: &Value, now: i64) -> bool {
    let Some(message_at) = epoch(&thread["latestUserMessageAt"]) else {
        return false;
    };
    if thread["status"] == "failed"
        || now.saturating_sub(message_at).abs() > QUEUED_TURN_START_GRACE_MS
    {
        return false;
    }
    if thread["latestRunId"].is_null() {
        return true;
    }
    [
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
    ]
    .into_iter()
    .all(|field| epoch(&thread[field]).is_none_or(|ts| ts < message_at))
}

fn pr_state_settles(
    thread: &Value,
    settings: &Value,
    state: &str,
    ended: i64,
    user_anchor: Option<i64>,
) -> bool {
    let merged = state == "merged";
    if state != "closed" && !merged {
        return false;
    }
    Some(ended) >= user_anchor
        && (!merged || setting(settings, thread, "sidebarAutoSettleOnMerge") == true)
}

fn is_delegated_app_thread(thread: &Value) -> bool {
    thread
        .pointer("/lineage/relationshipToParent")
        .and_then(Value::as_str)
        == Some("subagent")
        || thread.get("delegatedFrom").is_some_and(Value::is_object)
}

struct SubagentSettlementState {
    latest_run_id: Option<String>,
    latest_run_status: Option<String>,
    has_task: bool,
    has_blocking_task: bool,
}

fn subagent_ready_to_settle(
    thread: &Value,
    parent: Option<&Value>,
    subagent_state: &SubagentSettlementState,
) -> bool {
    let is_subagent = thread
        .pointer("/lineage/relationshipToParent")
        .and_then(Value::as_str)
        == Some("subagent");
    if !is_subagent {
        return true;
    }
    let parent_open = parent.is_some_and(|parent| {
        parent["deletedAt"].is_null()
            && parent["archivedAt"].is_null()
            && parent["settledOverride"].as_str() != Some("settled")
    });
    if !parent_open {
        return true;
    }
    let run_ended = matches!(
        subagent_state.latest_run_status.as_deref(),
        Some("completed" | "interrupted" | "failed" | "cancelled" | "rolled_back")
    );
    let child_done =
        run_ended || (subagent_state.latest_run_id.is_none() && subagent_state.has_task);
    child_done && !subagent_state.has_blocking_task
}

fn load_subagent_settlement_state(
    state: &AppState,
    child_thread_id: &str,
) -> SubagentSettlementState {
    let conn = state.db.conn.lock().unwrap();
    let latest_run: Option<(String, String)> = conn
        .query_row(
            "SELECT run_id, status FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1
             ORDER BY ordinal DESC, run_id DESC
             LIMIT 1",
            rusqlite::params![child_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let (latest_run_id, latest_run_status) = match latest_run {
        Some((id, status)) => (Some(id), Some(status)),
        None => (None, None),
    };
    let has_task = conn
        .query_row(
            "SELECT 1 FROM orchestration_v2_projection_subagents WHERE child_thread_id = ?1 LIMIT 1",
            rusqlite::params![child_thread_id],
            |_| Ok(()),
        )
        .is_ok();
    let has_blocking_task = conn
        .query_row(
            "SELECT 1 FROM orchestration_v2_projection_subagents
             WHERE child_thread_id = ?1
               AND (
                 status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                 OR completion_delivery_state IN ('pending', 'claimed')
               )
             LIMIT 1",
            rusqlite::params![child_thread_id],
            |_| Ok(()),
        )
        .is_ok();
    SubagentSettlementState {
        latest_run_id,
        latest_run_status,
        has_task,
        has_blocking_task,
    }
}

fn delegated_settlement_command(thread: &Value) -> Value {
    json!({
        "type": "thread.auto-settle",
        "threadId": thread["id"],
        "commandId": format!("rs3:settle:{}", uuid::Uuid::new_v4()),
        "snapshotAt": thread["updatedAt"],
    })
}

fn delegated_can_settle(
    thread: &Value,
    open_threads: &[Value],
    subagent_state: &SubagentSettlementState,
    now: i64,
) -> bool {
    if !is_delegated_app_thread(thread)
        || !thread["archivedAt"].is_null()
        || !thread["settledOverride"].is_null()
        || !thread["pinnedAt"].is_null()
        || !thread["autoSettleDisabledAt"].is_null()
        || !thread["pendingRuntimeRequest"].is_null()
        || pending_guest(thread)
        || !thread["activityRunStatus"].is_null()
        || !list(thread, "pendingBackgroundTasks").is_empty()
        || has_queued_turn_start(thread, now)
        || epoch(&thread["snoozedUntil"]).is_some_and(|until| until > now)
    {
        return false;
    }
    let parent = thread
        .pointer("/lineage/parentThreadId")
        .and_then(Value::as_str)
        .and_then(|parent_id| {
            open_threads
                .iter()
                .find(|candidate| candidate["id"].as_str() == Some(parent_id))
        });
    subagent_ready_to_settle(thread, parent, subagent_state)
}

fn settlement_at_with_pr(
    thread: &Value,
    settings: &Value,
    now: i64,
    live_pr: Option<&Value>,
) -> Option<i64> {
    if !thread["archivedAt"].is_null()
        || !thread["settledOverride"].is_null()
        || !thread["pinnedAt"].is_null()
        || !thread["autoSettleDisabledAt"].is_null()
        || !thread["pendingRuntimeRequest"].is_null()
        || pending_guest(thread)
        || !thread["activityRunStatus"].is_null()
        || !list(thread, "pendingBackgroundTasks").is_empty()
        || has_queued_turn_start(thread, now)
    {
        return None;
    }
    let links: Vec<_> = list(thread, "pullRequests")
        .iter()
        .filter(|link| link["linkStatus"] != "unlinked" && link["status"] != "unlinked")
        .filter(|link| {
            let state = link["snapshot"]["state"].as_str();
            let at = if state == Some("merged") {
                "mergedAt"
            } else {
                "closedAt"
            };
            state.is_none_or(|value| value == "open")
                || epoch(&link["linkedAt"]).is_none_or(|linked| {
                    epoch(&link["snapshot"][at]).is_some_and(|ended| ended >= linked)
                })
        })
        .collect();
    if links
        .iter()
        .any(|link| link["watch"].is_object() || link["snapshot"].is_null())
    {
        return None;
    }
    let activity = [
        "createdAt",
        "latestUserMessageAt",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
    ]
    .into_iter()
    .filter_map(|field| epoch(&thread[field]))
    .max()?;
    let user_anchor = epoch(&thread["latestResumingMessageAt"]).max(epoch(&thread["createdAt"]));
    let has_open_link = links.iter().any(|link| link["snapshot"]["state"] == "open");
    if !has_open_link {
        let terminal = if !links.is_empty() {
            links
                .iter()
                .map(|link| &link["snapshot"])
                .filter_map(|snapshot| {
                    let state = snapshot["state"].as_str()?;
                    let end = epoch(
                        &snapshot[if state == "merged" {
                            "mergedAt"
                        } else {
                            "closedAt"
                        }],
                    )?;
                    Some((end, state))
                })
                .max()
        } else {
            live_pr.and_then(|snapshot| {
                let state = snapshot["state"].as_str()?;
                let end = epoch(
                    &snapshot[if state == "merged" {
                        "mergedAt"
                    } else {
                        "closedAt"
                    }],
                )?;
                Some((end, state))
            })
        };
        if terminal.is_some_and(|(ended, state)| {
            pr_state_settles(thread, settings, state, ended, user_anchor)
        }) {
            return Some(activity);
        }
    }
    if epoch(&thread["snoozedUntil"]).is_some_and(|until| until > now) {
        return None;
    }
    let has_pr = !links.is_empty()
        || live_pr.is_some()
        || !thread["branchPullRequest"].is_null()
        || !thread["linkedPullRequest"].is_null();
    if has_pr && setting(settings, thread, "sidebarAutoSettleKeepPullRequests") == true {
        return None;
    }
    let duration = setting(settings, thread, "sidebarAutoSettleAfterDays")
        .as_i64()?
        .checked_mul(86_400_000)?;
    let inactivity = epoch(&thread["snoozedUntil"])
        .into_iter()
        .chain(epoch(&thread["lastSnoozeWakeAt"]))
        .fold(activity, i64::max);
    (duration >= 0 && inactivity < now.saturating_sub(duration)).then_some(inactivity)
}

#[cfg(test)]
fn settlement_at(thread: &Value, settings: &Value, now: i64) -> Option<i64> {
    settlement_at_with_pr(thread, settings, now, None)
}

fn next_deadline_ms(threads: &[Value], settings: &Value, now: i64) -> i64 {
    let mut earliest: Option<i64> = None;
    for thread in threads {
        if !thread["archivedAt"].is_null()
            || !thread["settledOverride"].is_null()
            || !thread["pinnedAt"].is_null()
            || !thread["autoSettleDisabledAt"].is_null()
            || !thread["pendingRuntimeRequest"].is_null()
            || pending_guest(thread)
            || !thread["activityRunStatus"].is_null()
            || !list(thread, "pendingBackgroundTasks").is_empty()
        {
            continue;
        }
        if let Some(until) = epoch(&thread["snoozedUntil"]).filter(|until| *until > now) {
            earliest = Some(earliest.map_or(until, |current| current.min(until)));
            continue;
        }
        let Some(days) = setting(settings, thread, "sidebarAutoSettleAfterDays").as_i64() else {
            continue;
        };
        let Some(duration) = (days >= 0)
            .then_some(days)
            .and_then(|d| d.checked_mul(86_400_000))
        else {
            continue;
        };
        let Some(activity) = [
            "createdAt",
            "latestUserMessageAt",
            "latestRunRequestedAt",
            "latestRunStartedAt",
            "latestRunCompletedAt",
            "lastSnoozeWakeAt",
            "snoozedUntil",
        ]
        .into_iter()
        .filter_map(|field| epoch(&thread[field]))
        .max() else {
            continue;
        };
        let deadline = activity.saturating_add(duration).saturating_add(1);
        if deadline > now {
            earliest = Some(earliest.map_or(deadline, |current| current.min(deadline)));
        }
    }
    earliest
        .map(|deadline| deadline.saturating_sub(now))
        .unwrap_or(MAX_SWEEP_SLEEP_MS)
        .clamp(MIN_SWEEP_SLEEP_MS, MAX_SWEEP_SLEEP_MS)
}

fn explicitly_linked_keys(threads: &[Value]) -> HashSet<(String, i64)> {
    let mut keys = HashSet::new();
    for thread in threads {
        for link in list(thread, "pullRequests") {
            if link["linkStatus"] == "unlinked" || link["status"] == "unlinked" {
                continue;
            }
            if let (Some(repo), Some(number)) =
                (link["repository"].as_str(), link["number"].as_i64())
            {
                keys.insert((repo.to_ascii_lowercase(), number));
            }
        }
    }
    keys
}

fn normalize_gh_pr(value: &Value) -> Option<Value> {
    let state = match value["state"].as_str()? {
        "OPEN" | "open" => "open",
        "CLOSED" | "closed" => "closed",
        "MERGED" | "merged" => "merged",
        _ => return None,
    };
    Some(json!({
        "state": state,
        "number": value["number"],
        "closedAt": value["closedAt"],
        "mergedAt": value["mergedAt"],
        "updatedAt": value["updatedAt"],
    }))
}

fn lookup_live_pr(
    state: &Arc<AppState>,
    thread: &Value,
    explicitly_linked: &HashSet<(String, i64)>,
    quiet_open: &mut HashMap<String, i64>,
    now: i64,
) -> Option<Value> {
    if !crate::forge::gh_available() {
        return None;
    }
    let reference = if !thread["linkedPullRequest"].is_null() {
        Some(&thread["linkedPullRequest"])
    } else if !thread["branchPullRequest"].is_null() {
        Some(&thread["branchPullRequest"])
    } else {
        None
    };
    if let Some(reference) = reference {
        let repo = reference["repository"].as_str()?;
        let number = reference["number"].as_i64()?;
        if thread["linkedPullRequest"].is_null()
            && explicitly_linked.contains(&(repo.to_ascii_lowercase(), number))
        {
            return None;
        }
        let key = format!(
            "{}\0{}\0{number}",
            reference["projectId"].as_str().unwrap_or_default(),
            repo.to_ascii_lowercase()
        );
        if quiet_open
            .get(&key)
            .is_some_and(|read_at| now.saturating_sub(*read_at) < QUIET_SYNC_INTERVAL_MS)
        {
            return Some(json!({"state": "open", "closedAt": null, "mergedAt": null}));
        }
        let number_str = number.to_string();
        let raw = crate::forge::gh_json(&[
            "pr",
            "view",
            &number_str,
            "--repo",
            repo,
            "--json",
            "number,state,closedAt,mergedAt,updatedAt",
        ])
        .ok()?;
        let snapshot = normalize_gh_pr(&raw)?;
        if snapshot["state"] == "open"
            && epoch(&snapshot["updatedAt"])
                .is_some_and(|updated| now.saturating_sub(updated) >= QUIET_AFTER_MS)
        {
            quiet_open.insert(key, now);
        }
        return Some(snapshot);
    }
    let branch = thread["branch"].as_str().filter(|b| !b.is_empty())?;
    let cwd = thread["worktreePath"]
        .as_str()
        .filter(|path| Path::new(path).join(".git").exists())
        .map(str::to_owned)
        .or_else(|| {
            let project_id = thread["projectId"].as_str()?;
            state.db.project_root(project_id)
        })?;
    if !Path::new(&cwd).join(".git").exists() {
        return None;
    }
    let out = crate::forge::run(
        Some(&cwd),
        &crate::forge::gh_bin(),
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "all",
            "--limit",
            "1",
            "--json",
            "number,state,closedAt,mergedAt,updatedAt,headRepositoryOwner,headRepository",
        ],
    )
    .ok()?;
    let list: Value = serde_json::from_str(out.trim()).ok()?;
    let first = list.as_array()?.first()?;
    if let (Some(owner), Some(name), Some(number)) = (
        first["headRepositoryOwner"]["login"].as_str(),
        first["headRepository"]["name"].as_str(),
        first["number"].as_i64(),
    ) {
        let repo = format!("{owner}/{name}").to_ascii_lowercase();
        if first["state"] != "OPEN" && explicitly_linked.contains(&(repo, number)) {
            return None;
        }
    }
    normalize_gh_pr(first)
}

pub(crate) fn start(state: &Arc<AppState>) {
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut quiet_open = HashMap::new();
        loop {
            let Some(state) = weak.upgrade() else {
                break;
            };
            let (next_sleep_ms, updated_quiet) = {
                let state = state.clone();
                let mut cache = std::mem::take(&mut quiet_open);
                tokio::task::spawn_blocking(move || {
                    let sleep_ms = sweep(&state, &mut cache);
                    (sleep_ms, cache)
                })
                .await
                .unwrap_or((MAX_SWEEP_SLEEP_MS, HashMap::new()))
            };
            quiet_open = updated_quiet;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(next_sleep_ms as u64)) => {}
                _ = SETTLEMENT_WAKE.notified() => {}
            }
        }
    });
}

fn sweep(state: &Arc<AppState>, quiet_open: &mut HashMap<String, i64>) -> i64 {
    let settings = state.settings.current();
    let enabled = |settings: &Value| {
        settings["sidebarAutoSettleAfterDays"].is_number()
            || settings["sidebarAutoSettleOnMerge"] == true
    };
    let auto_enabled = enabled(&settings)
        || settings["projectSettingsOverrides"]
            .as_object()
            .is_some_and(|entries| entries.values().any(enabled));
    let now = crate::auth::now_ms();
    quiet_open.retain(|_, read_at| now.saturating_sub(*read_at) < QUIET_SYNC_INTERVAL_MS);
    let all_threads = state.db.threads(true);
    let explicitly_linked = explicitly_linked_keys(&all_threads);
    let threads = state.db.threads(false);
    for thread in &threads {
        let Some(id) = thread["id"].as_str() else {
            continue;
        };
        if is_delegated_app_thread(thread) {
            let subagent_state = load_subagent_settlement_state(state, id);
            if !delegated_can_settle(thread, &threads, &subagent_state, now) {
                continue;
            }
            let command = delegated_settlement_command(thread);
            let _ = tokio::runtime::Handle::current()
                .block_on(crate::threads::dispatch_command(state, &command));
            continue;
        }
        if !auto_enabled {
            continue;
        }
        let has_stored_links = list(thread, "pullRequests")
            .iter()
            .any(|link| link["linkStatus"] != "unlinked" && link["status"] != "unlinked");
        let mut activity = settlement_at_with_pr(thread, &settings, now, None);
        if !has_stored_links
            && (activity.is_none()
                || (setting(&settings, thread, "sidebarAutoSettleKeepPullRequests") == true
                    && !thread["branch"].is_null()))
            && (!thread["linkedPullRequest"].is_null()
                || !thread["branchPullRequest"].is_null()
                || !thread["branch"].is_null())
        {
            if let Some(live_pr) =
                lookup_live_pr(state, thread, &explicitly_linked, quiet_open, now)
            {
                activity = settlement_at_with_pr(thread, &settings, now, Some(&live_pr));
            }
        }
        let Some(activity) = activity else {
            continue;
        };
        let command = json!({"type":"thread.auto-settle","threadId":id,
            "commandId":format!("rs3:settle:{}",uuid::Uuid::new_v4()),
            "snapshotAt":thread["updatedAt"],"settledAt":crate::auth::iso(activity)});
        let _ = tokio::runtime::Handle::current()
            .block_on(crate::threads::dispatch_command(state, &command));
    }
    next_deadline_ms(&threads, &settings, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inactivity_respects_project_settings_and_snooze() {
        let mut thread = json!({"projectId":"p","createdAt":"2026-01-01T10:00:00Z"});
        let settings = json!({"sidebarAutoSettleAfterDays":null,
            "projectSettingsOverrides":{"p":{"sidebarAutoSettleAfterDays":2}}});
        let now = epoch(&json!("2026-01-05T10:00:00Z")).unwrap();
        assert_eq!(
            settlement_at(&thread, &settings, now),
            epoch(&thread["createdAt"])
        );
        thread["snoozedUntil"] = json!("2026-01-04T10:00:00Z");
        assert_eq!(settlement_at(&thread, &settings, now), None);
    }

    #[test]
    fn visiting_does_not_reset_inactivity_but_run_start_does() {
        let mut thread = json!({
            "projectId": "p",
            "createdAt": "2026-01-01T10:00:00Z",
            "lastVisitedAt": "2026-01-05T09:00:00Z"
        });
        let settings = json!({"sidebarAutoSettleAfterDays": 2});
        let now = epoch(&json!("2026-01-05T10:00:00Z")).unwrap();
        assert_eq!(
            settlement_at(&thread, &settings, now),
            epoch(&thread["createdAt"])
        );
        thread["latestRunStartedAt"] = json!("2026-01-04T10:00:00Z");
        assert_eq!(settlement_at(&thread, &settings, now), None);
    }

    #[test]
    fn queued_turn_start_blocks_auto_settlement_within_grace_window() {
        let mut thread = json!({
            "projectId": "p",
            "createdAt": "2026-01-01T10:00:00Z",
            "latestUserMessageAt": "2026-01-05T09:59:00Z",
            "latestRunId": "run-1",
            "latestRunCompletedAt": "2026-01-04T10:00:00Z"
        });
        let settings = json!({"sidebarAutoSettleAfterDays": 0});
        let now = epoch(&json!("2026-01-05T10:00:00Z")).unwrap();
        assert!(has_queued_turn_start(&thread, now));
        assert_eq!(settlement_at(&thread, &settings, now), None);
        thread["status"] = json!("failed");
        assert!(!has_queued_turn_start(&thread, now));
        assert_eq!(
            settlement_at(&thread, &settings, now),
            epoch(&thread["latestUserMessageAt"])
        );
    }

    #[test]
    fn live_pr_settles_on_merge_and_blocks_when_keep_pull_requests_is_enabled() {
        let thread = json!({
            "projectId": "p",
            "createdAt": "2026-01-01T10:00:00Z",
            "latestUserMessageAt": "2026-01-02T10:00:00Z",
            "branch": "feat/x"
        });
        let now = epoch(&json!("2026-01-05T10:00:00Z")).unwrap();
        let merged = normalize_gh_pr(&json!({
            "number": 42,
            "state": "MERGED",
            "mergedAt": "2026-01-03T10:00:00Z",
            "closedAt": null,
            "updatedAt": "2026-01-03T10:00:00Z"
        }))
        .unwrap();
        assert_eq!(
            settlement_at_with_pr(
                &thread,
                &json!({"sidebarAutoSettleOnMerge": false}),
                now,
                Some(&merged),
            ),
            None
        );
        assert_eq!(
            settlement_at_with_pr(
                &thread,
                &json!({"sidebarAutoSettleOnMerge": true}),
                now,
                Some(&merged),
            ),
            epoch(&thread["latestUserMessageAt"])
        );
        let open = normalize_gh_pr(&json!({
            "number": 42,
            "state": "OPEN",
            "mergedAt": null,
            "closedAt": null,
            "updatedAt": "2026-01-03T10:00:00Z"
        }))
        .unwrap();
        assert_eq!(
            settlement_at_with_pr(
                &thread,
                &json!({"sidebarAutoSettleAfterDays": 1, "sidebarAutoSettleKeepPullRequests": true}),
                now,
                Some(&open),
            ),
            None
        );
    }

    #[test]
    fn next_deadline_tracks_snooze_and_inactivity_and_linked_keys_ignore_unlinked() {
        let threads = vec![
            json!({
                "projectId": "p",
                "createdAt": "2026-01-01T10:00:00Z",
                "snoozedUntil": "2026-01-01T10:00:15Z",
                "pullRequests": [
                    {"repository": "Org/Repo", "number": 7, "linkStatus": "linked"},
                    {"repository": "Org/Repo", "number": 8, "linkStatus": "unlinked"}
                ]
            }),
            json!({
                "projectId": "p",
                "createdAt": "2026-01-01T10:00:00Z"
            }),
        ];
        let now = epoch(&json!("2026-01-01T10:00:00Z")).unwrap();
        let settings = json!({"sidebarAutoSettleAfterDays": 1});
        assert_eq!(next_deadline_ms(&threads, &settings, now), 15_000);
        let keys = explicitly_linked_keys(&threads);
        assert!(keys.contains(&("org/repo".to_string(), 7)));
        assert!(!keys.contains(&("org/repo".to_string(), 8)));
    }

    #[test]
    fn delegated_app_thread_matches_ts_store_rule_and_omits_settled_at() {
        let now = epoch(&json!("2026-01-05T10:00:00Z")).unwrap();
        let no_subagent = SubagentSettlementState {
            latest_run_id: None,
            latest_run_status: None,
            has_task: false,
            has_blocking_task: false,
        };
        let delegated = json!({
            "id": "del-1",
            "projectId": "p",
            "updatedAt": "2026-01-05T09:30:00Z",
            "delegatedFrom": { "environmentId": "env-a", "threadId": "t-a", "title": "Parent" },
            "createdAt": "2026-01-05T09:00:00Z",
            "latestRunCompletedAt": "2026-01-05T09:30:00Z"
        });
        assert!(is_delegated_app_thread(&delegated));
        assert!(delegated_can_settle(&delegated, &[], &no_subagent, now));
        let cmd = delegated_settlement_command(&delegated);
        assert!(cmd.get("settledAt").is_none());
        assert_eq!(cmd["snapshotAt"], json!("2026-01-05T09:30:00Z"));

        let mut snoozed = delegated.clone();
        snoozed["snoozedUntil"] = json!("2026-01-05T11:00:00Z");
        assert!(!delegated_can_settle(&snoozed, &[], &no_subagent, now));

        let mut pr_watch = delegated.clone();
        pr_watch["pendingBackgroundTasks"] = json!([{ "kind": "pull_request_watch" }]);
        assert!(!delegated_can_settle(&pr_watch, &[], &no_subagent, now));

        let subagent = json!({
            "id": "sub-1",
            "projectId": "p",
            "lineage": { "parentThreadId": "parent-1", "relationshipToParent": "subagent" },
            "createdAt": "2026-01-05T09:00:00Z",
            "latestRunCompletedAt": "2026-01-05T09:30:00Z"
        });
        let open_parent = json!({ "id": "parent-1", "archivedAt": null, "settledOverride": null });
        let settled_parent =
            json!({ "id": "parent-1", "archivedAt": null, "settledOverride": "settled" });
        let archived_parent = json!({ "id": "parent-1", "archivedAt": "2026-01-05T09:00:00Z" });
        let ended_run = SubagentSettlementState {
            latest_run_id: Some("r1".into()),
            latest_run_status: Some("completed".into()),
            has_task: true,
            has_blocking_task: false,
        };
        let running_run = SubagentSettlementState {
            latest_run_id: Some("r1".into()),
            latest_run_status: Some("running".into()),
            has_task: true,
            has_blocking_task: false,
        };
        let task_only_done = SubagentSettlementState {
            latest_run_id: None,
            latest_run_status: None,
            has_task: true,
            has_blocking_task: false,
        };
        let blocked_delivery = SubagentSettlementState {
            latest_run_id: Some("r1".into()),
            latest_run_status: Some("completed".into()),
            has_task: true,
            has_blocking_task: true,
        };

        // Missing, settled, or archived parent allows settling even without child run info.
        assert!(delegated_can_settle(&subagent, &[], &no_subagent, now));
        assert!(delegated_can_settle(
            &subagent,
            &[settled_parent],
            &running_run,
            now
        ));
        assert!(delegated_can_settle(
            &subagent,
            &[archived_parent],
            &running_run,
            now
        ));

        // Open parent requires child run ended (or task-only) and no blocking subagent task.
        assert!(delegated_can_settle(
            &subagent,
            std::slice::from_ref(&open_parent),
            &ended_run,
            now
        ));
        assert!(delegated_can_settle(
            &subagent,
            std::slice::from_ref(&open_parent),
            &task_only_done,
            now
        ));
        assert!(!delegated_can_settle(
            &subagent,
            std::slice::from_ref(&open_parent),
            &running_run,
            now
        ));
        assert!(!delegated_can_settle(
            &subagent,
            std::slice::from_ref(&open_parent),
            &no_subagent,
            now
        ));
        assert!(!delegated_can_settle(
            &subagent,
            &[open_parent],
            &blocked_delivery,
            now
        ));
    }
}
