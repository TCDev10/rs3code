use crate::orchestration::list;
use crate::orchestration_commands::{epoch, pending_guest};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

fn setting<'a>(settings: &'a Value, thread: &Value, key: &str) -> &'a Value {
    let project = thread["projectId"].as_str().unwrap_or_default();
    settings["projectSettingsOverrides"][project]
        .get(key)
        .unwrap_or(&settings[key])
}

const QUEUED_TURN_START_GRACE_MS: i64 = 120_000;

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

fn settlement_at(thread: &Value, settings: &Value, now: i64) -> Option<i64> {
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
    if !links.iter().any(|link| link["snapshot"]["state"] == "open")
        && links
            .iter()
            .map(|link| &link["snapshot"])
            .filter_map(|snapshot| {
                let merged = snapshot["state"] == "merged";
                let end = epoch(&snapshot[if merged { "mergedAt" } else { "closedAt" }])?;
                Some((end, merged))
            })
            .max()
            .is_some_and(|(ended, merged)| {
                Some(ended) >= user_anchor
                    && (!merged || setting(settings, thread, "sidebarAutoSettleOnMerge") == true)
            })
    {
        return Some(activity);
    }
    if epoch(&thread["snoozedUntil"]).is_some_and(|until| until > now) {
        return None;
    }
    let has_pr = !links.is_empty()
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
            let _ = tokio::task::spawn_blocking(move || sweep(&state)).await;
        }
    });
}

fn sweep(state: &Arc<AppState>) {
    let settings = state.settings.current();
    let enabled = |settings: &Value| {
        settings["sidebarAutoSettleAfterDays"].is_number()
            || settings["sidebarAutoSettleOnMerge"] == true
    };
    if !enabled(&settings)
        && !settings["projectSettingsOverrides"]
            .as_object()
            .is_some_and(|entries| entries.values().any(enabled))
    {
        return;
    }
    let now = crate::auth::now_ms();
    for thread in state.db.threads(false) {
        let Some(id) = thread["id"].as_str() else {
            continue;
        };
        let Some(activity) = settlement_at(&thread, &settings, now) else {
            continue;
        };
        let command = json!({"type":"thread.auto-settle","threadId":id,
            "commandId":format!("rs3:settle:{}",uuid::Uuid::new_v4()),
            "snapshotAt":thread["updatedAt"],"settledAt":crate::auth::iso(activity)});
        let _ = tokio::runtime::Handle::current()
            .block_on(crate::threads::dispatch_command(state, &command));
    }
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
}
