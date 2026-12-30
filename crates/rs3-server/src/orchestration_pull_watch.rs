use crate::db::Database;
use crate::orchestration::{list, required};
use crate::state::AppState;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Bounds consecutive comment-only wakes to stop bot reply loops; check, conflict, or push news resets it.
const PULL_REQUEST_WATCH_WAKE_LIMIT: u64 = 10;
/// How long a head may go without any check before the agent is told none reported.
const PULL_REQUEST_WATCH_NO_CHECKS_MS: i64 = 15 * 60_000;

struct Change {
    snapshot: Value,
    watch: Value,
    ended: bool,
    wake: Option<(&'static str, &'static str)>,
}

fn is_review_acknowledgement(remark: &Value) -> bool {
    let login = remark["author"]["login"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let login = login.strip_suffix("[bot]").unwrap_or(&login);
    if login != "coderabbitai" {
        return false;
    }
    let body = remark["body"].as_str().unwrap_or_default();
    let prefix: String = body.chars().take(1_000).collect();
    prefix.contains("<!-- This is an auto-generated reply by CodeRabbit -->")
        && (prefix.contains("Full review triggered.") || prefix.contains("Review triggered."))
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
    let mut awaiting_approval = BTreeSet::new();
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
            Some("ACTION_REQUIRED") => {
                awaiting_approval.insert(name);
            }
            Some("FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "STARTUP_FAILURE" | "STALE") => {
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
    let head_moved = !old["headSha"].is_null() && !same_head;
    let conflicting = mergeability == "conflicting";
    let all_passed = checks_state == Some("passing") && awaiting_approval.is_empty();
    let checks_end = old["until"] != "merged" && all_passed;
    let ended = status != "open" || checks_end;
    let old_failed: BTreeSet<_> = list(old, "failedChecks")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let approval_announced = if head_moved {
        false
    } else {
        old["approvalAnnounced"] == true
    };
    let new_failure = !failed.is_empty() && (!same_head || !failed.is_subset(&old_failed));
    let new_approval = !approval_announced && !awaiting_approval.is_empty() && !initial;

    let now_ms = chrono::DateTime::parse_from_rfc3339(now)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    let mut checks_awaited_since = if !checks.is_empty() {
        None
    } else if head_moved || initial {
        Some(now.to_owned())
    } else {
        old["checksAwaitedSince"].as_str().map(str::to_owned)
    };
    let mut no_checks_wake = false;
    if let Some(ref since) = checks_awaited_since {
        if let Ok(since_dt) = chrono::DateTime::parse_from_rfc3339(since) {
            if now_ms.saturating_sub(since_dt.timestamp_millis()) >= PULL_REQUEST_WATCH_NO_CHECKS_MS
            {
                no_checks_wake = true;
                checks_awaited_since = None;
                pending = false;
            } else {
                pending = true;
            }
        }
    }

    let own = response["viewer"]["login"]
        .as_str()
        .or_else(|| response["author"]["login"].as_str())
        .map(str::to_ascii_lowercase);
    let mut remarks_through = old["remarksThrough"].as_str().unwrap_or(now).to_owned();
    let through_ms = chrono::DateTime::parse_from_rfc3339(&remarks_through)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    let mut remark_ids: Vec<String> = list(old, "remarkIds")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let mut actionable_remarks = false;
    if let Some(remarks) = response["comments"].as_array() {
        let mut latest_ms = through_ms;
        let mut latest_ts = remarks_through.clone();
        let mut latest_ids = Vec::new();
        for remark in remarks {
            let active_at = remark["updatedAt"]
                .as_str()
                .or_else(|| remark["createdAt"].as_str());
            let Some(active_at) = active_at else {
                continue;
            };
            let Ok(at_dt) = chrono::DateTime::parse_from_rfc3339(active_at) else {
                continue;
            };
            let at_ms = at_dt.timestamp_millis();
            let id = remark["id"].as_str().unwrap_or_default();
            if at_ms < through_ms || (at_ms == through_ms && remark_ids.iter().any(|x| x == id)) {
                continue;
            }
            let author = remark["author"]["login"]
                .as_str()
                .map(str::to_ascii_lowercase);
            if author.is_some() && author == own {
                continue;
            }
            if !is_review_acknowledgement(remark) {
                actionable_remarks = true;
            }
            if at_ms > latest_ms {
                latest_ms = at_ms;
                latest_ts = active_at.to_owned();
                latest_ids.clear();
                latest_ids.push(id.to_owned());
            } else if at_ms == latest_ms {
                latest_ids.push(id.to_owned());
            }
        }
        if latest_ms > through_ms {
            remarks_through = latest_ts;
            remark_ids = latest_ids;
        } else {
            remark_ids.extend(latest_ids);
        }
    }

    let old_wakes = old["wakes"].as_u64().unwrap_or(0);
    let merge_queue_removed_at = response["mergeQueueRemoval"]["removedAt"]
        .as_str()
        .or_else(|| response["mergeQueueRemoval"].as_str());
    let old_queue_removed = old["mergeQueueRemovedAt"].as_str();
    let merge_queue_removed =
        merge_queue_removed_at.is_some() && merge_queue_removed_at != old_queue_removed && !initial;
    let rebase_required = response["rebaseRequired"] == true
        || response["mergeStateStatus"].as_str() == Some("BEHIND");
    let new_rebase_required =
        rebase_required && (!same_head || old["rebaseRequired"] != true) && !initial;

    let core_wake = if status == "merged" {
        Some(("completed", "Pull request merged"))
    } else if status == "closed" {
        Some(("completed", "Pull request closed"))
    } else if merge_queue_removed {
        Some(("failed", "Pull request removed from merge queue"))
    } else if conflicting && (!same_head || old["conflicting"] != true) && !initial {
        Some(("failed", "Pull request has merge conflicts"))
    } else if new_rebase_required {
        Some(("failed", "Pull request needs rebase"))
    } else if new_failure && (!initial || old["checksPending"] == true) {
        Some(("failed", "Pull request checks failed"))
    } else if new_approval {
        Some(("waiting", "Pull request checks awaiting approval"))
    } else if all_passed
        && (!same_head || old["passed"] != true)
        && (!initial || old["checksPending"] == true)
    {
        Some(("completed", "Pull request checks passed"))
    } else if no_checks_wake {
        Some(("completed", "No pull request checks reported"))
    } else {
        None
    };

    let (wake, next_wakes) = if let Some(wake) = core_wake {
        (Some(wake), 0)
    } else if actionable_remarks && old_wakes < PULL_REQUEST_WATCH_WAKE_LIMIT {
        (
            Some(("completed", "New pull request comments")),
            old_wakes.saturating_add(1),
        )
    } else {
        (None, if head_moved { 0 } else { old_wakes })
    };

    watch["headSha"] = json!(head);
    watch["failedChecks"] = json!(failed);
    watch["passedChecks"] = json!(passed);
    watch["passed"] = json!(all_passed);
    watch["checksPending"] = json!(pending);
    watch["conflicting"] = json!(conflicting);
    watch["rebaseRequired"] = json!(rebase_required);
    if let Some(removed_at) = merge_queue_removed_at {
        watch["mergeQueueRemovedAt"] = json!(removed_at);
    }
    watch["approvalAnnounced"] = json!(approval_announced || !awaiting_approval.is_empty());
    watch["awaitingApproval"] = json!(awaiting_approval);
    watch["checksAwaitedSince"] = match checks_awaited_since {
        Some(ts) => json!(ts),
        None => Value::Null,
    };
    watch["remarksThrough"] = json!(remarks_through);
    watch["remarkIds"] = json!(remark_ids);
    watch["wakes"] = json!(next_wakes);
    watch.as_object_mut()?.remove("awaitingBaseline");
    Some(Change {
        snapshot,
        watch,
        ended,
        wake,
    })
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn safe_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'))
}

fn safe_repo_path(repo: &str) -> bool {
    !repo.is_empty()
        && repo
            .split('/')
            .all(|part| safe_component(part))
}

fn is_gitlab_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "gitlab.com" || lower.contains("gitlab")
}

fn is_bitbucket_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "bitbucket.org" || lower.contains("bitbucket")
}

fn is_azure_devops_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "dev.azure.com" || lower.ends_with(".visualstudio.com")
}

pub(crate) fn is_supported_host(host: &str) -> bool {
    host == "github.com"
        || is_gitlab_host(host)
        || is_bitbucket_host(host)
        || is_azure_devops_host(host)
}

async fn run_json_cli(program: &str, args: &[&str], envs: &[(&str, &str)]) -> Option<Value> {
    use tokio::io::AsyncReadExt;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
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

fn url_encode_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

pub(crate) fn normalize_gitlab_mr(mr: &Value, notes: Option<&Value>) -> Option<Value> {
    let state = match mr["state"].as_str()?.to_ascii_lowercase().as_str() {
        "opened" => "OPEN",
        "merged" => "MERGED",
        "closed" => "CLOSED",
        _ => return None,
    };
    let head_sha = mr["sha"]
        .as_str()
        .or_else(|| mr["diff_refs"]["head_sha"].as_str())?;
    let mergeable = if mr["has_conflicts"] == true {
        "CONFLICTING"
    } else if matches!(
        mr["detailed_merge_status"].as_str().or(mr["merge_status"].as_str()),
        Some("mergeable" | "can_be_merged")
    ) {
        "MERGEABLE"
    } else {
        "UNKNOWN"
    };
    let merge_state_status = match mr["detailed_merge_status"].as_str().unwrap_or("") {
        "need_rebase" => Some("BEHIND"),
        _ => None,
    };
    let mut rollup = Vec::new();
    if let Some(pipeline_status) = mr["head_pipeline"]["status"].as_str() {
        let conclusion = match pipeline_status.to_ascii_lowercase().as_str() {
            "success" => "SUCCESS",
            "failed" | "canceled" | "cancelled" => "FAILURE",
            "manual" => "ACTION_REQUIRED",
            "skipped" => "SKIPPED",
            _ => "",
        };
        let state_label = match conclusion {
            "" => "PENDING",
            other => other,
        };
        rollup.push(json!({
            "name": "gitlab-pipeline",
            "state": state_label,
            "conclusion": if conclusion.is_empty() { Value::Null } else { json!(conclusion) },
        }));
    }
    let comments: Vec<Value> = notes
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|note| note["system"] != true)
        .map(|note| {
            json!({
                "id": note["id"].to_string(),
                "author": { "login": note["author"]["username"].as_str().unwrap_or_default() },
                "body": note["body"].as_str().unwrap_or_default(),
                "createdAt": note["created_at"],
                "updatedAt": note["updated_at"].as_str().or_else(|| note["created_at"].as_str()),
            })
        })
        .collect();
    Some(json!({
        "state": state,
        "title": mr["title"].as_str().unwrap_or_default(),
        "headRefName": mr["source_branch"].as_str().unwrap_or_default(),
        "headRefOid": head_sha,
        "baseRefName": mr["target_branch"].as_str().unwrap_or_default(),
        "isDraft": mr["draft"] == true || mr["work_in_progress"] == true,
        "updatedAt": mr["updated_at"],
        "mergedAt": mr["merged_at"],
        "closedAt": mr["closed_at"],
        "mergeable": mergeable,
        "mergeStateStatus": merge_state_status,
        "statusCheckRollup": rollup,
        "author": { "login": mr["author"]["username"].as_str().unwrap_or_default() },
        "comments": comments,
    }))
}

pub(crate) fn normalize_bitbucket_pr(
    pr: &Value,
    statuses: Option<&Value>,
    comments_json: Option<&Value>,
) -> Option<Value> {
    let state = match pr["state"].as_str()?.to_ascii_uppercase().as_str() {
        "OPEN" => "OPEN",
        "MERGED" => "MERGED",
        "DECLINED" | "SUPERSEDED" => "CLOSED",
        _ => return None,
    };
    let head_sha = pr["source"]["commit"]["hash"]
        .as_str()
        .or_else(|| pr["merge_commit"]["hash"].as_str())?;
    let rollup: Vec<Value> = statuses
        .and_then(|s| s["values"].as_array().or_else(|| s.as_array()))
        .into_iter()
        .flatten()
        .map(|entry| {
            let raw = entry["state"].as_str().unwrap_or("").to_ascii_uppercase();
            let (st, conclusion) = match raw.as_str() {
                "SUCCESSFUL" => ("SUCCESS", Some("SUCCESS")),
                "FAILED" | "STOPPED" => ("FAILURE", Some("FAILURE")),
                _ => ("PENDING", None),
            };
            json!({
                "name": entry["name"].as_str().or_else(|| entry["key"].as_str()).unwrap_or("bitbucket-check"),
                "state": st,
                "conclusion": conclusion,
            })
        })
        .collect();
    let comments: Vec<Value> = comments_json
        .and_then(|c| c["values"].as_array().or_else(|| c.as_array()))
        .into_iter()
        .flatten()
        .map(|c| {
            json!({
                "id": c["id"].to_string(),
                "author": { "login": c["user"]["nickname"].as_str().or_else(|| c["user"]["display_name"].as_str()).unwrap_or_default() },
                "body": c["content"]["raw"].as_str().unwrap_or_default(),
                "createdAt": c["created_on"],
                "updatedAt": c["updated_on"].as_str().or_else(|| c["created_on"].as_str()),
            })
        })
        .collect();
    Some(json!({
        "state": state,
        "title": pr["title"].as_str().unwrap_or_default(),
        "headRefName": pr["source"]["branch"]["name"].as_str().unwrap_or_default(),
        "headRefOid": head_sha,
        "baseRefName": pr["destination"]["branch"]["name"].as_str().unwrap_or_default(),
        "isDraft": pr["draft"] == true,
        "updatedAt": pr["updated_on"],
        "mergedAt": if state == "MERGED" { pr["updated_on"].clone() } else { Value::Null },
        "closedAt": if state == "CLOSED" { pr["updated_on"].clone() } else { Value::Null },
        "mergeable": "UNKNOWN",
        "mergeStateStatus": Value::Null,
        "statusCheckRollup": rollup,
        "author": { "login": pr["author"]["nickname"].as_str().or_else(|| pr["author"]["display_name"].as_str()).unwrap_or_default() },
        "comments": comments,
    }))
}

pub(crate) fn normalize_azure_devops_pr(pr: &Value) -> Option<Value> {
    let state = match pr["status"].as_str()?.to_ascii_lowercase().as_str() {
        "active" => "OPEN",
        "completed" => "MERGED",
        "abandoned" => "CLOSED",
        _ => return None,
    };
    let head_sha = pr["lastMergeSourceCommit"]["commitId"]
        .as_str()
        .or_else(|| pr["lastMergeCommit"]["commitId"].as_str())?;
    fn strip_ref(s: &str) -> &str {
        s.strip_prefix("refs/heads/").unwrap_or(s)
    }
    let mergeable = match pr["mergeStatus"].as_str().unwrap_or("").to_ascii_lowercase().as_str() {
        "succeeded" => "MERGEABLE",
        "conflicts" => "CONFLICTING",
        _ => "UNKNOWN",
    };
    let closed_at = pr["closedDate"].clone();
    Some(json!({
        "state": state,
        "title": pr["title"].as_str().unwrap_or_default(),
        "headRefName": strip_ref(pr["sourceRefName"].as_str().unwrap_or_default()),
        "headRefOid": head_sha,
        "baseRefName": strip_ref(pr["targetRefName"].as_str().unwrap_or_default()),
        "isDraft": pr["isDraft"] == true,
        "updatedAt": closed_at.as_str().or_else(|| pr["creationDate"].as_str()),
        "mergedAt": if state == "MERGED" { closed_at.clone() } else { Value::Null },
        "closedAt": if state == "CLOSED" { closed_at } else { Value::Null },
        "mergeable": mergeable,
        "mergeStateStatus": Value::Null,
        "statusCheckRollup": [],
        "author": { "login": pr["createdBy"]["uniqueName"].as_str().or_else(|| pr["createdBy"]["displayName"].as_str()).unwrap_or_default() },
        "comments": [],
    }))
}

async fn github(link: &Value) -> Option<Value> {
    if link["host"] != "github.com" {
        return None;
    }
    let repo = link["repository"].as_str()?;
    let (owner, name) = repo.split_once('/')?;
    if !safe_component(owner) || !safe_component(name) {
        return None;
    }
    let number = link["number"]
        .as_u64()
        .filter(|number| *number > 0)?
        .to_string();
    let repo_arg = format!("github.com/{repo}");
    run_json_cli(
        "gh",
        &[
            "pr",
            "view",
            &number,
            "--repo",
            &repo_arg,
            "--json",
            "state,title,headRefName,headRefOid,baseRefName,isDraft,updatedAt,mergedAt,closedAt,mergeable,mergeStateStatus,statusCheckRollup,author,comments",
        ],
        &[("GH_PROMPT_DISABLED", "1")],
    )
    .await
}

async fn gitlab(link: &Value) -> Option<Value> {
    let host = link["host"].as_str()?;
    if !is_gitlab_host(host) || !safe_host(host) {
        return None;
    }
    let repo = link["repository"].as_str()?;
    if !safe_repo_path(repo) {
        return None;
    }
    let number = link["number"]
        .as_u64()
        .filter(|number| *number > 0)?
        .to_string();
    let encoded = url_encode_path(repo);
    let mr_path = format!("projects/{encoded}/merge_requests/{number}");
    let notes_path = format!("projects/{encoded}/merge_requests/{number}/notes?per_page=50");
    let mr = run_json_cli("glab", &["api", "--hostname", host, &mr_path], &[]).await?;
    let notes = run_json_cli("glab", &["api", "--hostname", host, &notes_path], &[]).await;
    normalize_gitlab_mr(&mr, notes.as_ref())
}

async fn bitbucket_get(url: &str) -> Option<Value> {
    let token = std::env::var("BITBUCKET_TOKEN")
        .or_else(|_| std::env::var("BITBUCKET_ACCESS_TOKEN"))
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let (status, body) = crate::providers::process::http_get(url, Some(&token), 12_000).await.ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_str(&body).ok()
}

async fn bitbucket(link: &Value) -> Option<Value> {
    let host = link["host"].as_str()?;
    if !is_bitbucket_host(host) || !safe_host(host) {
        return None;
    }
    let repo = link["repository"].as_str()?;
    let (owner, name) = repo.split_once('/')?;
    if !safe_component(owner) || !safe_component(name) {
        return None;
    }
    let number = link["number"].as_u64().filter(|number| *number > 0)?;
    let base = format!("https://api.bitbucket.org/2.0/repositories/{repo}/pullrequests/{number}");
    let pr = bitbucket_get(&base).await?;
    let statuses = bitbucket_get(&format!("{base}/statuses")).await;
    let comments = bitbucket_get(&format!("{base}/comments?pagelen=50")).await;
    normalize_bitbucket_pr(&pr, statuses.as_ref(), comments.as_ref())
}

async fn azure_devops(link: &Value) -> Option<Value> {
    let host = link["host"].as_str()?;
    if !is_azure_devops_host(host) || !safe_host(host) {
        return None;
    }
    let number = link["number"]
        .as_u64()
        .filter(|number| *number > 0)?
        .to_string();
    let pr = run_json_cli("az", &["repos", "pr", "show", "--id", &number, "--output", "json"], &[]).await?;
    normalize_azure_devops_pr(&pr)
}

pub(crate) async fn fetch_pull_request(link: &Value) -> Option<Value> {
    let host = link["host"].as_str()?;
    if host == "github.com" {
        github(link).await
    } else if is_gitlab_host(host) {
        gitlab(link).await
    } else if is_bitbucket_host(host) {
        bitbucket(link).await
    } else if is_azure_devops_host(host) {
        azure_devops(link).await
    } else {
        None
    }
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
    let mut rows = conn
        .prepare(
            "SELECT t.thread_id,link.value
               FROM orchestration_v2_projection_threads t,json_each(t.payload_json,'$.pullRequests') link
              WHERE t.archived_at IS NULL AND t.deleted_at IS NULL
                AND json_type(link.value,'$.watch')='object'",
        )
        .map_err(|error| error.to_string())?;
    let rows = rows
        .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| error.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (id, raw) = row.map_err(|error| error.to_string())?;
        let link: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        if link["host"]
            .as_str()
            .is_some_and(is_supported_host)
        {
            out.push((id, link));
        }
    }
    Ok(out)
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
                let Some(response) = fetch_pull_request(&link).await else {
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

    #[test]
    fn remarks_filter_author_and_coderabbit_and_cap_wakes() {
        let now = "2026-01-01T10:00:00Z";
        let link = json!({"watch":{"startedAt":now,"headSha":"a","remarksThrough":"2026-01-01T09:00:00Z","wakes":0}});
        let response = json!({
            "state":"OPEN","title":"Test","headRefName":"topic","baseRefName":"main","headRefOid":"a",
            "author":{"login":"me"},
            "statusCheckRollup":[],
            "comments":[
                {"id":"1","author":{"login":"me"},"body":"self","createdAt":"2026-01-01T09:30:00Z"},
                {"id":"2","author":{"login":"coderabbitai[bot]"},"body":"<!-- This is an auto-generated reply by CodeRabbit -->\nFull review triggered.","createdAt":"2026-01-01T09:35:00Z"}
            ]
        });
        let quiet = read_changes(&link, &response, now).unwrap();
        assert!(quiet.wake.is_none());

        let mut response_with_reviewer = response.clone();
        response_with_reviewer["comments"].as_array_mut().unwrap().push(json!({
            "id":"3","author":{"login":"reviewer"},"body":"Please rename this","createdAt":"2026-01-01T09:40:00Z"
        }));
        let woke = read_changes(&link, &response_with_reviewer, now).unwrap();
        assert_eq!(woke.wake, Some(("completed", "New pull request comments")));
        assert_eq!(woke.watch["wakes"], 1);

        let mut capped = link.clone();
        capped["watch"]["wakes"] = json!(PULL_REQUEST_WATCH_WAKE_LIMIT);
        let ignored = read_changes(&capped, &response_with_reviewer, now).unwrap();
        assert!(ignored.wake.is_none());
    }

    #[test]
    fn checks_awaiting_approval_wakes_once() {
        let now = "2026-01-01T10:00:00Z";
        let mut link = json!({"watch":{"startedAt":now,"headSha":"a"}});
        let response = json!({
            "state":"OPEN","title":"Test","headRefName":"topic","baseRefName":"main","headRefOid":"a",
            "statusCheckRollup":[{"name":"deploy","conclusion":"ACTION_REQUIRED"}]
        });
        let first = read_changes(&link, &response, now).unwrap();
        assert_eq!(
            first.wake,
            Some(("waiting", "Pull request checks awaiting approval"))
        );
        link["watch"] = first.watch;
        let second = read_changes(&link, &response, now).unwrap();
        assert!(second.wake.is_none());
    }

    #[test]
    fn merge_queue_removal_and_rebase_wake_once() {
        let now = "2026-01-01T10:00:00Z";
        let mut link = json!({"watch":{"startedAt":now,"headSha":"a"}});
        let removed = json!({
            "state":"OPEN","title":"Test","headRefName":"topic","baseRefName":"main","headRefOid":"a",
            "statusCheckRollup":[],
            "mergeQueueRemoval":{"removedAt":"2026-01-01T09:55:00Z"}
        });
        let first = read_changes(&link, &removed, now).unwrap();
        assert_eq!(
            first.wake,
            Some(("failed", "Pull request removed from merge queue"))
        );
        link["watch"] = first.watch;
        assert!(read_changes(&link, &removed, now).unwrap().wake.is_none());

        let behind = json!({
            "state":"OPEN","title":"Test","headRefName":"topic","baseRefName":"main","headRefOid":"a",
            "statusCheckRollup":[],
            "mergeStateStatus":"BEHIND",
            "mergeQueueRemoval":{"removedAt":"2026-01-01T09:55:00Z"}
        });
        let rebase = read_changes(&link, &behind, now).unwrap();
        assert_eq!(rebase.wake, Some(("failed", "Pull request needs rebase")));
        link["watch"] = rebase.watch;
        assert!(read_changes(&link, &behind, now).unwrap().wake.is_none());
    }

    #[test]
    fn normalizes_gitlab_bitbucket_and_azure_devops_pull_requests() {
        let gl = normalize_gitlab_mr(
            &json!({
                "state": "opened",
                "title": "Add widget",
                "source_branch": "feat/widget",
                "target_branch": "main",
                "sha": "gl123",
                "draft": false,
                "has_conflicts": false,
                "detailed_merge_status": "need_rebase",
                "updated_at": "2026-01-01T10:00:00Z",
                "head_pipeline": { "status": "failed" },
                "author": { "username": "alice" }
            }),
            Some(&json!([
                { "id": 10, "system": false, "body": "LGTM", "created_at": "2026-01-01T10:01:00Z", "author": { "username": "bob" } },
                { "id": 11, "system": true, "body": "assigned", "created_at": "2026-01-01T10:02:00Z", "author": { "username": "bob" } }
            ])),
        )
        .unwrap();
        assert_eq!(gl["state"], "OPEN");
        assert_eq!(gl["headRefOid"], "gl123");
        assert_eq!(gl["mergeStateStatus"], "BEHIND");
        assert_eq!(gl["statusCheckRollup"][0]["conclusion"], "FAILURE");
        assert_eq!(gl["comments"].as_array().unwrap().len(), 1);

        let bb = normalize_bitbucket_pr(
            &json!({
                "state": "MERGED",
                "title": "Ship fix",
                "source": { "branch": { "name": "fix" }, "commit": { "hash": "bb999" } },
                "destination": { "branch": { "name": "main" } },
                "updated_on": "2026-01-02T10:00:00Z",
                "author": { "nickname": "carol" }
            }),
            Some(&json!({ "values": [{ "name": "ci", "state": "SUCCESSFUL" }] })),
            Some(&json!({ "values": [{ "id": 4, "content": { "raw": "Nice" }, "created_on": "2026-01-02T09:00:00Z", "user": { "nickname": "dave" } }] })),
        )
        .unwrap();
        assert_eq!(bb["state"], "MERGED");
        assert_eq!(bb["statusCheckRollup"][0]["conclusion"], "SUCCESS");
        assert_eq!(bb["comments"][0]["body"], "Nice");

        let az = normalize_azure_devops_pr(&json!({
            "status": "active",
            "title": "ADO change",
            "sourceRefName": "refs/heads/topic",
            "targetRefName": "refs/heads/main",
            "lastMergeSourceCommit": { "commitId": "az777" },
            "mergeStatus": "conflicts",
            "isDraft": false,
            "creationDate": "2026-01-03T10:00:00Z",
            "createdBy": { "uniqueName": "eve@example.com" }
        }))
        .unwrap();
        assert_eq!(az["state"], "OPEN");
        assert_eq!(az["headRefName"], "topic");
        assert_eq!(az["mergeable"], "CONFLICTING");
        assert!(is_supported_host("github.com"));
        assert!(is_supported_host("gitlab.example.com"));
        assert!(is_supported_host("bitbucket.org"));
        assert!(is_supported_host("dev.azure.com"));
    }
}
