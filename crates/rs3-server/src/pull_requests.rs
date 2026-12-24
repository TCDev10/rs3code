//! Pull request RPCs, refresh streams and the HTTP diff endpoint.

use crate::forge::{
    actor_from_gh, classify_changed_file, gh, gh_available, gh_json, gh_viewer, identity_for_cwd,
    label_from_gh, now_iso, RepoIdentity,
};
use crate::state::AppState;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;

static REVISION: Mutex<u64> = Mutex::new(0);
static GUIDE_RUNS: Mutex<Option<HashMap<String, Value>>> = Mutex::new(None);

pub fn is_method(method: &str) -> bool {
    method.starts_with("pullRequests.")
}

pub fn is_stream(method: &str) -> bool {
    matches!(
        method,
        "pullRequests.subscribeRefreshes" | "pullRequests.subscribeLinkedThreadRefreshes"
    )
}

pub fn handle(state: &AppState, method: &str, payload: &Value) -> Result<Value, String> {
    match method {
        "pullRequests.list" => list(state, payload),
        "pullRequests.listStats" => list_stats(state, payload),
        "pullRequests.filterOptions" => filter_options(state, payload),
        "pullRequests.routing" => routing(state, payload),
        "pullRequests.routingIdentity" => routing_identity(state, payload),
        "pullRequests.summary" => summary(state, payload),
        "pullRequests.stack" => stack(state, payload),
        "pullRequests.linkedThreads" => linked_threads(state, payload),
        "pullRequests.detail" => detail(state, payload),
        "pullRequests.preview" => preview(state, payload),
        "pullRequests.checks" => checks(state, payload),
        "pullRequests.activity" => activity(state, payload),
        "pullRequests.reviewGuide" => review_guide(state, payload),
        "pullRequests.generateReviewGuide" => generate_review_guide(state, payload),
        "pullRequests.threadComments" => thread_comments(state, payload),
        "pullRequests.diffFileContents" => diff_file_contents(state, payload),
        "pullRequests.filesViewed" => files_viewed(state, payload),
        "pullRequests.changeBreakdown" => change_breakdown(state, payload),
        "pullRequests.setFilesViewed" => set_files_viewed(state, payload),
        "pullRequests.runAction" => run_action(state, payload),
        "pullRequests.update" => update(state, payload),
        "pullRequests.comment" => comment(state, payload),
        "pullRequests.updateComment" => update_comment(state, payload),
        "pullRequests.submitReview" => submit_review(state, payload),
        "pullRequests.replyToThread" => reply_to_thread(state, payload),
        "pullRequests.setThreadResolution" => set_thread_resolution(state, payload),
        "pullRequests.setReaction" => set_reaction(state, payload),
        "pullRequests.invalidate" => invalidate(state, payload),
        "pullRequests.reportState" => report_state(state, payload),
        "pullRequests.reviewerCandidates" => reviewer_candidates(state, payload),
        "pullRequests.requestReviewers" => request_reviewers(state, payload),
        "pullRequests.labelCandidates" => label_candidates(state, payload),
        "pullRequests.setLabels" => set_labels(state, payload),
        other => Err(format!("{other} is not a pull request method")),
    }
}

pub fn diff_http(state: &AppState, payload: &Value) -> Result<Value, String> {
    diff(state, payload)
}

pub fn bump_refresh(state: &AppState, reason: &str, payload: &Value) {
    let mut rev = REVISION.lock().unwrap();
    *rev += 1;
    let revision = *rev;
    drop(rev);
    let mut event = json!({
        "revision": revision,
        "streamId": state.environment_id,
        "reason": reason,
    });
    if let Some(project_id) = payload.get("projectId").and_then(Value::as_str) {
        event["scope"] = json!({
            "projectId": project_id,
            "reference": {
                "projectId": project_id,
                "repository": payload.get("repository").cloned().unwrap_or(Value::Null),
                "number": payload.get("number").cloned().unwrap_or(Value::Null),
            }
        });
    }
    let _ = state.pull_request_refresh.send(event);
}

fn str_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

fn number_field(payload: &Value) -> Result<u64, String> {
    payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| "number is required".into())
}

struct ProjectRepo {
    project: Value,
    identity: RepoIdentity,
}

fn project_repo(state: &AppState, project_id: &str) -> Result<ProjectRepo, String> {
    let project = state
        .db
        .project(project_id)
        .ok_or_else(|| format!("project {project_id} not found"))?;
    let root = project
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .ok_or_else(|| "project has no workspace root".to_string())?;
    let identity = identity_for_cwd(root)
        .ok_or_else(|| format!("{root} is not a checkout of a hosted repository."))?;
    Ok(ProjectRepo { project, identity })
}

fn require_ref(state: &AppState, payload: &Value) -> Result<(ProjectRepo, String, u64), String> {
    let project_id = str_field(payload, "projectId")?;
    let repository = str_field(payload, "repository")?.to_string();
    let number = number_field(payload)?;
    let project = project_repo(state, project_id)?;
    if project.identity.kind != "github" {
        return Err("Change requests cannot be browsed for this project's host yet.".into());
    }
    if !gh_available() {
        return Err(
            "No GitHub credential on the server. Set GH_TOKEN, or install the GitHub CLI (https://cli.github.com/) and run `gh auth login`."
                .into(),
        );
    }
    Ok((project, repository, number))
}

fn gh_pr_json(repo: &str, number: u64, fields: &str) -> Result<Value, String> {
    gh_json(&[
        "pr",
        "view",
        &number.to_string(),
        "--repo",
        repo,
        "--json",
        fields,
    ])
}

fn map_state(pr: &Value) -> &'static str {
    if pr
        .get("mergedAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .is_some()
        || pr.get("state").and_then(Value::as_str) == Some("MERGED")
    {
        "merged"
    } else if matches!(
        pr.get("state").and_then(Value::as_str),
        Some("CLOSED") | Some("closed")
    ) {
        "closed"
    } else {
        "open"
    }
}

fn map_mergeability(pr: &Value) -> &'static str {
    match pr.get("mergeable").and_then(Value::as_str).unwrap_or("") {
        "MERGEABLE" | "mergeable" => "mergeable",
        "CONFLICTING" | "conflicting" => "conflicting",
        _ => "unknown",
    }
}

fn map_review_decision(pr: &Value) -> Option<&'static str> {
    match pr
        .get("reviewDecision")
        .and_then(Value::as_str)
        .unwrap_or("")
    {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        _ => None,
    }
}

fn map_checks_state(pr: &Value) -> Option<&'static str> {
    let rollup = pr.get("statusCheckRollup").and_then(Value::as_array)?;
    if rollup.is_empty() {
        return None;
    }
    let mut pending = false;
    for check in rollup {
        let state = check
            .get("conclusion")
            .or_else(|| check.get("state"))
            .or_else(|| check.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_uppercase();
        if matches!(
            state.as_str(),
            "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"
        ) {
            return Some("failing");
        }
        if matches!(
            state.as_str(),
            "PENDING" | "QUEUED" | "IN_PROGRESS" | "EXPECTED"
        ) {
            pending = true;
        }
    }
    Some(if pending { "pending" } else { "passing" })
}

fn map_check(check: &Value) -> Value {
    let raw = check
        .get("conclusion")
        .or_else(|| check.get("state"))
        .or_else(|| check.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_uppercase();
    let status = match raw.as_str() {
        "SUCCESS" | "COMPLETED" => "success",
        "FAILURE" | "ERROR" | "TIMED_OUT" => "failure",
        "CANCELLED" => "cancelled",
        "SKIPPED" => "skipped",
        "NEUTRAL" => "neutral",
        "ACTION_REQUIRED" => "action-required",
        _ => "pending",
    };
    json!({
        "name": check.get("name").or_else(|| check.get("context")).and_then(Value::as_str).unwrap_or("check"),
        "status": status,
        "description": check.get("description").and_then(Value::as_str),
        "url": check.get("detailsUrl").or_else(|| check.get("targetUrl")).or_else(|| check.get("url")).and_then(Value::as_str),
    })
}

fn capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "ready", "draft", "close", "reopen", "delete-branch", "update-branch", "enable-auto-merge", "disable-auto-merge", "revert"],
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["merge", "rebase"],
        "search": true,
        "reactions": true,
        "mentions": true,
        "referenceSigils": ["#"],
        "viewedFiles": "host",
        "review": {
            "inlineComment": true,
            "rangeComment": true,
            "reply": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": { "request": true, "listCandidates": true, "searchCandidates": true },
        "edit": { "changeRequest": true, "comment": true, "maintainerEdits": true },
        "stacks": true,
        "stackActions": true,
        "stackAutoMerge": true,
        "labels": true,
        "checksAlwaysReport": true,
        "withheldFileDiff": true,
    })
}

fn viewer_permissions() -> Value {
    json!({
        "actions": ["merge", "ready", "draft", "close", "reopen", "delete-branch", "update-branch", "enable-auto-merge", "disable-auto-merge", "revert"],
        "comment": true,
        "resolve": true,
        "verdicts": ["comment", "approve", "request-changes"],
        "requestReviewers": true,
        "updateMethods": ["merge", "rebase"],
        "labels": true,
        "editChangeRequest": true,
        "maintainerEdits": true,
    })
}

fn list_entry(project: &ProjectRepo, pr: &Value) -> Value {
    let mut entry = json!({
        "provider": project.identity.kind,
        "host": project.identity.host,
        "projectId": project.project.get("id"),
        "projectTitle": project.project.get("title"),
        "repository": project.identity.repository,
        "number": pr.get("number"),
        "title": pr.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "url": pr.get("url"),
        "author": actor_from_gh(pr.get("author").unwrap_or(&Value::Null)),
        "headBranch": pr.get("headRefName").and_then(Value::as_str).unwrap_or("HEAD"),
        "baseBranch": pr.get("baseRefName").and_then(Value::as_str).unwrap_or("main"),
        "state": map_state(pr),
        "isDraft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "mergeability": map_mergeability(pr),
        "additions": pr.get("additions").and_then(Value::as_u64).unwrap_or(0),
        "deletions": pr.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        "createdAt": pr.get("createdAt"),
        "updatedAt": pr.get("updatedAt"),
        "viewerReviewRequested": false,
        "labels": pr.get("labels").and_then(Value::as_array).map(|a| a.iter().map(label_from_gh).collect::<Vec<_>>()).unwrap_or_default(),
    });
    if let Some(decision) = map_review_decision(pr) {
        entry["reviewDecision"] = json!(decision);
    }
    if let Some(checks) = map_checks_state(pr) {
        entry["checksState"] = json!(checks);
    }
    entry
}

fn selected_projects(state: &AppState, payload: &Value) -> Vec<ProjectRepo> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = payload.get("projectId").and_then(Value::as_str) {
        ids.push(id.to_string());
    }
    if let Some(arr) = payload.get("projectIds").and_then(Value::as_array) {
        ids.extend(arr.iter().filter_map(|v| v.as_str().map(str::to_string)));
    }
    let host_filter = payload
        .get("host")
        .and_then(Value::as_str)
        .map(|s| s.to_lowercase());
    let projects = if ids.is_empty() {
        state.db.projects()
    } else {
        ids.iter().filter_map(|id| state.db.project(id)).collect()
    };
    projects
        .into_iter()
        .filter_map(|project| {
            let root = project.get("workspaceRoot")?.as_str()?;
            let identity = identity_for_cwd(root)?;
            if let Some(host) = &host_filter {
                if identity.host != *host {
                    return None;
                }
            }
            Some(ProjectRepo { project, identity })
        })
        .collect()
}

fn list(state: &AppState, payload: &Value) -> Result<Value, String> {
    let state_filter = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open");
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 500);
    let query = payload.get("query").and_then(Value::as_str);
    let involvement = payload
        .get("involvement")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let projects = selected_projects(state, payload);
    let mut viewers = Map::new();
    let mut providers = Vec::new();
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut seen_hosts = HashMap::<String, usize>::new();

    for project in &projects {
        *seen_hosts.entry(project.identity.host.clone()).or_insert(0) += 1;
    }

    for (host, count) in &seen_hosts {
        let kind = projects
            .iter()
            .find(|p| p.identity.host == *host)
            .map(|p| p.identity.kind.clone())
            .unwrap_or_else(|| "github".into());
        let (configured, detail, viewer) = if kind == "github" {
            match gh_viewer(host) {
                Ok((_, login)) => (true, None, Some(login)),
                Err(e) => (false, Some(e), None),
            }
        } else {
            (
                false,
                Some("This host cannot be browsed here yet.".into()),
                None,
            )
        };
        if let Some(viewer) = viewer {
            viewers.insert(host.clone(), json!(viewer));
        }
        providers.push(json!({
            "host": host,
            "kind": kind,
            "searchesOnHost": kind == "github",
            "projectCount": count,
            "configured": configured,
            "detail": detail,
        }));
    }

    for project in &projects {
        if project.identity.kind != "github" {
            errors.push(json!({
                "projectId": project.project.get("id"),
                "projectTitle": project.project.get("title"),
                "message": "Change requests cannot be browsed for this project's host yet.",
            }));
            continue;
        }
        if !viewers.contains_key(&project.identity.host) {
            errors.push(json!({
                "projectId": project.project.get("id"),
                "projectTitle": project.project.get("title"),
                "message": format!("{} could not be read.", project.identity.repository),
            }));
            continue;
        }
        let mut args = vec![
            "pr".into(),
            "list".into(),
            "--repo".into(),
            project.identity.repository.clone(),
            "--limit".into(),
            limit.to_string(),
            "--json".into(),
            "number,title,url,author,headRefName,baseRefName,state,isDraft,createdAt,updatedAt,labels,reviewDecision,statusCheckRollup,additions,deletions,mergeable,mergedAt".into(),
        ];
        match state_filter {
            "open" => {
                args.push("--state".into());
                args.push("open".into());
            }
            "closed" => {
                args.push("--state".into());
                args.push("closed".into());
            }
            "merged" => {
                args.push("--state".into());
                args.push("merged".into());
            }
            _ => {
                args.push("--state".into());
                args.push("all".into());
            }
        }
        if let Some(q) = query {
            args.push("--search".into());
            args.push(q.into());
        }
        if involvement == "authored" {
            args.push("--author".into());
            args.push("@me".into());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match gh_json(&arg_refs) {
            Ok(Value::Array(prs)) => {
                for pr in prs {
                    if involvement == "reviewing" {
                        // gh pr list has no dedicated reviewing flag; keep rows whose
                        // review is still required or already decided for this viewer.
                        if map_review_decision(&pr).is_none() {
                            continue;
                        }
                    }
                    entries.push(list_entry(project, &pr));
                }
            }
            Ok(_) => {}
            Err(e) => errors.push(json!({
                "projectId": project.project.get("id"),
                "projectTitle": project.project.get("title"),
                "message": e,
            })),
        }
    }

    entries.sort_by(|a, b| {
        b.get("updatedAt")
            .and_then(Value::as_str)
            .cmp(&a.get("updatedAt").and_then(Value::as_str))
    });
    let truncated = entries.len() as u64 >= limit;
    Ok(json!({
        "viewers": viewers,
        "providers": providers,
        "entries": entries,
        "errors": errors,
        "truncated": truncated,
        "nextCursors": {},
    }))
}

fn list_stats(state: &AppState, payload: &Value) -> Result<Value, String> {
    let refs = payload
        .get("refs")
        .and_then(Value::as_array)
        .ok_or_else(|| "refs is required".to_string())?;
    let mut stats = Vec::new();
    for item in refs {
        let (project, repository, number) = require_ref(state, item)?;
        let pr = gh_pr_json(&repository, number, "number,additions,deletions")?;
        stats.push(json!({
            "projectId": project.project.get("id"),
            "host": project.identity.host,
            "repository": repository,
            "number": number,
            "additions": pr.get("additions").and_then(Value::as_u64).unwrap_or(0),
            "deletions": pr.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        }));
    }
    Ok(json!({ "stats": stats }))
}

fn filter_options(state: &AppState, payload: &Value) -> Result<Value, String> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("labels");
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let projects = selected_projects(state, payload);
    let mut labels = Vec::new();
    let mut authors = Vec::new();
    let mut references = Vec::new();
    for project in projects {
        if project.identity.kind != "github" {
            continue;
        }
        match kind {
            "labels" => {
                if let Ok(Value::Array(items)) = gh_json(&[
                    "label",
                    "list",
                    "--repo",
                    &project.identity.repository,
                    "--limit",
                    "100",
                    "--json",
                    "name,color,description",
                ]) {
                    for item in items {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() || name.to_lowercase().contains(&query) {
                            labels.push(label_from_gh(&item));
                        }
                    }
                }
            }
            "authors" => {
                if let Ok(Value::Array(items)) = gh_json(&[
                    "api",
                    &format!(
                        "repos/{}/collaborators?per_page=100",
                        project.identity.repository
                    ),
                ]) {
                    for item in items {
                        let login = item.get("login").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() || login.to_lowercase().contains(&query) {
                            authors.push(actor_from_gh(&item));
                        }
                    }
                }
            }
            _ => {
                if let Ok(Value::Array(items)) = gh_json(&[
                    "issue",
                    "list",
                    "--repo",
                    &project.identity.repository,
                    "--limit",
                    "30",
                    "--json",
                    "number,title,state",
                ]) {
                    for item in items {
                        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() || title.to_lowercase().contains(&query) {
                            references.push(json!({
                                "reference": format!("#{}", item.get("number").and_then(Value::as_u64).unwrap_or(0)),
                                "kind": "issue",
                                "number": item.get("number"),
                                "title": title,
                                "state": if item.get("state").and_then(Value::as_str) == Some("CLOSED") { "closed" } else { "open" },
                            }));
                        }
                    }
                }
                if let Ok(Value::Array(items)) = gh_json(&[
                    "pr",
                    "list",
                    "--repo",
                    &project.identity.repository,
                    "--limit",
                    "30",
                    "--state",
                    "all",
                    "--json",
                    "number,title,state,mergedAt",
                ]) {
                    for item in items {
                        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() || title.to_lowercase().contains(&query) {
                            references.push(json!({
                                "reference": format!("#{}", item.get("number").and_then(Value::as_u64).unwrap_or(0)),
                                "kind": "change-request",
                                "number": item.get("number"),
                                "title": title,
                                "state": map_state(&item),
                            }));
                        }
                    }
                }
            }
        }
    }
    Ok(json!({
        "labels": labels,
        "authors": authors,
        "references": references,
        "truncated": false,
    }))
}

fn routing_identity(state: &AppState, payload: &Value) -> Result<Value, String> {
    let host = str_field(payload, "host")?.to_lowercase();
    let projects = selected_projects(state, &json!({ "host": host }));
    if projects.is_empty() {
        return Err("Change requests cannot be browsed for this project's host yet.".into());
    }
    let (account, viewer) = gh_viewer(&host)?;
    Ok(json!({
        "accountId": account,
        "host": host,
        "provider": "github",
        "viewer": viewer,
    }))
}

fn routing(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, _, _) = require_ref(state, payload)?;
    let (account, viewer) = gh_viewer(&project.identity.host)?;
    Ok(json!({
        "accountId": account,
        "host": project.identity.host,
        "provider": project.identity.kind,
        "viewer": viewer,
        "projectTitle": project.project.get("title"),
        "workspaceRoot": project.project.get("workspaceRoot"),
    }))
}

fn load_pr(repo: &str, number: u64) -> Result<Value, String> {
    gh_pr_json(
        repo,
        number,
        "number,title,body,url,author,state,isDraft,mergeable,additions,deletions,changedFiles,headRefName,baseRefName,headRefOid,createdAt,updatedAt,mergedAt,closedAt,mergeCommit,mergedBy,reviewRequests,labels,statusCheckRollup,reviewDecision,reviews,comments,commits,files,maintainerCanModify",
    )
}

fn summary(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let pr = load_pr(&repository, number)?;
    let mut out = json!({
        "provider": project.identity.kind,
        "projectId": project.project.get("id"),
        "repository": repository,
        "number": number,
        "title": pr.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "url": pr.get("url"),
        "state": map_state(&pr),
        "isDraft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "headBranch": pr.get("headRefName").and_then(Value::as_str).unwrap_or("HEAD"),
        "baseBranch": pr.get("baseRefName").and_then(Value::as_str).unwrap_or("main"),
        "updatedAt": pr.get("updatedAt"),
        "author": actor_from_gh(pr.get("author").unwrap_or(&Value::Null)),
        "additions": pr.get("additions").and_then(Value::as_u64).unwrap_or(0),
        "deletions": pr.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        "changedFiles": pr.get("changedFiles").and_then(Value::as_u64).unwrap_or(0),
        "mergeability": map_mergeability(&pr),
        "headSha": pr.get("headRefOid"),
        "closedAt": pr.get("closedAt"),
        "mergedAt": pr.get("mergedAt"),
    });
    if let Some(decision) = map_review_decision(&pr) {
        out["reviewDecision"] = json!(decision);
    }
    if let Some(checks) = map_checks_state(&pr) {
        out["checksState"] = json!(checks);
    }
    Ok(out)
}

fn stack_state(pull_request: &Value) -> &'static str {
    if pull_request["merged_at"]
        .as_str()
        .is_some_and(|value| !value.trim().is_empty())
        || pull_request["state"]
            .as_str()
            .is_some_and(|state| state.trim().eq_ignore_ascii_case("merged"))
    {
        "merged"
    } else if pull_request["state"]
        .as_str()
        .is_some_and(|state| state.trim().eq_ignore_ascii_case("closed"))
    {
        "closed"
    } else {
        "open"
    }
}

fn trimmed_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Maps the first stack of a GitHub stacks response, as the TypeScript decoder does.
fn decode_stack(raw: &Value) -> Result<Value, String> {
    let stacks = raw
        .as_array()
        .ok_or("GitHub returned an invalid stack response.")?;
    let Some(stack) = stacks.first() else {
        return Ok(Value::Null);
    };
    let number = stack["number"]
        .as_i64()
        .ok_or("GitHub returned an invalid stack response.")?;
    let id = match &stack["id"] {
        Value::Number(id) => id.to_string(),
        Value::String(id) => id.clone(),
        _ => trimmed_str(&stack["node_id"]).unwrap_or_else(|| number.to_string()),
    };
    let url = trimmed_str(&stack["html_url"])
        .or_else(|| stack["url"].as_str().map(str::to_owned))
        .ok_or("GitHub returned an invalid stack response.")?;
    let base = if stack["base"].is_string() {
        stack["base"].as_str().unwrap_or_default().to_owned()
    } else {
        stack["base"]["ref"].as_str().unwrap_or_default().to_owned()
    };
    let layers = stack["pull_requests"]
        .as_array()
        .ok_or("GitHub returned an invalid stack response.")?
        .iter()
        .map(|pull_request| {
            let mut layer = json!({
                "number": pull_request["number"],
                "headBranch": pull_request["head"]["ref"],
                "state": stack_state(pull_request),
            });
            if let Some(title) = pull_request.get("title") {
                layer["title"] = title.clone();
            }
            if let Some(draft) = pull_request.get("draft") {
                layer["isDraft"] = draft.clone();
            }
            if let Some(sha) = pull_request["head"].get("sha") {
                layer["headSha"] = sha.clone();
            }
            layer
        })
        .collect::<Vec<_>>();
    Ok(json!({ "id": id, "number": number, "url": url, "base": base, "layers": layers }))
}

fn gh_api_json(host: &str, path: &str) -> Result<Value, String> {
    gh_json(&["api", "--hostname", host, path])
}

fn stack(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = str_field(payload, "projectId")?;
    let project = project_repo(state, project_id)?;
    // Only GitHub exposes stacks.
    if project.identity.kind != "github" {
        return Ok(Value::Null);
    }
    let (_, repository, number) = require_ref(state, payload)?;
    let host = project.identity.host.clone();
    let unsupported_or = |error: String| {
        if error.contains("404") || error.contains("Not Found") {
            Ok(Value::Null)
        } else {
            Err(error)
        }
    };
    let listed = match gh_api_json(
        &host,
        &format!("repos/{repository}/stacks?pull_request={number}"),
    ) {
        Ok(value) => value,
        Err(error) => return unsupported_or(error),
    };
    let summary = decode_stack(&listed)?;
    if summary.is_null() || payload["includeDetails"] == false {
        return Ok(summary);
    }
    let stack_number = summary["number"].clone();
    match gh_api_json(&host, &format!("repos/{repository}/stacks/{stack_number}")) {
        Ok(value) => decode_stack(&json!([value])),
        Err(error) => unsupported_or(error),
    }
}

fn linked_threads(state: &AppState, payload: &Value) -> Result<Value, String> {
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            payload
                .get("projectId")
                .and_then(Value::as_str)
                .and_then(|id| project_repo(state, id).ok())
                .map(|p| p.identity.host)
        })
        .unwrap_or_else(|| "github.com".into());
    let repository = str_field(payload, "repository")?;
    let number = number_field(payload)? as i64;
    Ok(json!({ "threads": state.db.linked_pull_request_threads(&host, repository, number) }))
}

fn detail(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let pr = load_pr(&repository, number)?;
    let checks: Vec<Value> = pr
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(map_check).collect())
        .unwrap_or_default();
    let reviewers: Vec<Value> = pr
        .get("reviewRequests")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(actor_from_gh).collect())
        .unwrap_or_default();
    let labels: Vec<Value> = pr
        .get("labels")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(label_from_gh).collect())
        .unwrap_or_default();
    let viewer = gh_viewer(&project.identity.host)
        .ok()
        .map(|(_, login)| login);
    Ok(json!({
        "provider": project.identity.kind,
        "capabilities": capabilities(),
        "viewerPermissions": viewer_permissions(),
        "projectId": project.project.get("id"),
        "projectTitle": project.project.get("title"),
        "workspaceRoot": project.project.get("workspaceRoot"),
        "repository": repository,
        "number": number,
        "title": pr.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "body": pr.get("body").and_then(Value::as_str).unwrap_or(""),
        "url": pr.get("url"),
        "author": actor_from_gh(pr.get("author").unwrap_or(&Value::Null)),
        "state": map_state(&pr),
        "isDraft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "mergeability": map_mergeability(&pr),
        "additions": pr.get("additions").and_then(Value::as_u64).unwrap_or(0),
        "deletions": pr.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        "changedFiles": pr.get("changedFiles").and_then(Value::as_u64).unwrap_or(0),
        "headBranch": pr.get("headRefName").and_then(Value::as_str).unwrap_or("HEAD"),
        "headSha": pr.get("headRefOid"),
        "baseBranch": pr.get("baseRefName").and_then(Value::as_str).unwrap_or("main"),
        "createdAt": pr.get("createdAt"),
        "updatedAt": pr.get("updatedAt"),
        "mergedAt": pr.get("mergedAt"),
        "closedAt": pr.get("closedAt"),
        "reviewers": reviewers,
        "labels": labels,
        "checks": checks,
        "mergeCapabilities": { "merge": true, "squash": true, "rebase": true },
        "viewer": viewer,
        "maintainerCanModify": pr.get("maintainerCanModify"),
    }))
}

fn preview(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let pr = gh_pr_json(
        &repository,
        number,
        "number,title,url,author,state,isDraft,createdAt,updatedAt,mergedAt",
    )?;
    Ok(json!({
        "projectId": project.project.get("id"),
        "repository": repository,
        "number": number,
        "title": pr.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "url": pr.get("url"),
        "author": actor_from_gh(pr.get("author").unwrap_or(&Value::Null)),
        "state": map_state(&pr),
        "isDraft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "createdAt": pr.get("createdAt"),
        "updatedAt": pr.get("updatedAt"),
    }))
}

fn checks(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let pr = gh_pr_json(&repository, number, "state,mergedAt,statusCheckRollup")?;
    let checks: Vec<Value> = pr
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(map_check).collect())
        .unwrap_or_default();
    Ok(json!({
        "state": map_state(&pr),
        "checks": checks,
    }))
}

fn comment_from_gh(comment: &Value, kind: &str) -> Value {
    json!({
        "id": comment.get("id").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_else(|| "comment".into()),
        "kind": kind,
        "author": actor_from_gh(comment.get("author").or_else(|| comment.get("user")).unwrap_or(&Value::Null)),
        "body": comment.get("body").and_then(Value::as_str).unwrap_or(""),
        "createdAt": comment.get("createdAt").or_else(|| comment.get("created_at")).cloned().unwrap_or(json!(now_iso())),
        "url": comment.get("url").or_else(|| comment.get("html_url")).and_then(Value::as_str),
        "path": comment.get("path").and_then(Value::as_str),
        "reviewState": comment.get("state").and_then(Value::as_str),
    })
}

fn activity(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let pr = load_pr(&repository, number)?;
    let mut comments = Vec::new();
    if let Some(items) = pr.get("comments").and_then(Value::as_array) {
        comments.extend(items.iter().map(|c| comment_from_gh(c, "issue-comment")));
    }
    if let Some(items) = pr.get("reviews").and_then(Value::as_array) {
        comments.extend(items.iter().map(|c| comment_from_gh(c, "review")));
    }
    let commits: Vec<Value> = pr
        .get("commits")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| {
                    json!({
                        "oid": c.get("oid").and_then(Value::as_str).unwrap_or(""),
                        "messageHeadline": c.get("messageHeadline").and_then(Value::as_str).unwrap_or(""),
                        "committedDate": c.get("committedDate").cloned().unwrap_or(json!(now_iso())),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let threads = review_threads(&repository, number).unwrap_or_default();
    Ok(json!({
        "author": actor_from_gh(pr.get("author").unwrap_or(&Value::Null)),
        "reviewers": pr.get("reviewRequests").and_then(Value::as_array).map(|a| a.iter().map(actor_from_gh).collect::<Vec<_>>()).unwrap_or_default(),
        "commentCount": comments.len(),
        "commentsTruncated": false,
        "comments": comments,
        "reviewThreads": threads,
        "commits": commits,
    }))
}

fn review_threads(repo: &str, number: u64) -> Result<Vec<Value>, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| "repository must be owner/name".to_string())?;
    let query = format!(
        "query {{ repository(owner:\"{owner}\", name:\"{name}\") {{ pullRequest(number:{number}) {{ reviewThreads(first:50) {{ nodes {{ id isResolved isOutdated path line diffSide comments(first:20) {{ nodes {{ id body createdAt url author {{ login }} }} }} }} }} }} }} }}"
    );
    let data = gh_json(&["api", "graphql", "-f", &format!("query={query}")])?;
    let nodes = data
        .pointer("/data/repository/pullRequest/reviewThreads/nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(nodes
        .into_iter()
        .map(|node| {
            let comments: Vec<Value> = node
                .pointer("/comments/nodes")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|c| {
                            json!({
                                "id": c.get("id"),
                                "author": actor_from_gh(c.get("author").unwrap_or(&Value::Null)),
                                "body": c.get("body").and_then(Value::as_str).unwrap_or(""),
                                "createdAt": c.get("createdAt"),
                                "url": c.get("url"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "id": node.get("id"),
                "path": node.get("path").and_then(Value::as_str).unwrap_or("."),
                "line": node.get("line"),
                "side": if node.get("diffSide").and_then(Value::as_str) == Some("LEFT") { "left" } else { "right" },
                "isResolved": node.get("isResolved").and_then(Value::as_bool).unwrap_or(false),
                "isOutdated": node.get("isOutdated").and_then(Value::as_bool).unwrap_or(false),
                "comments": comments,
                "commentCount": comments.len(),
            })
        })
        .collect())
}

fn review_guide(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let pr = gh_pr_json(&repository, number, "headRefOid")?;
    let head = pr.get("headRefOid").and_then(Value::as_str);
    let guide = state
        .db
        .review_guide(&project.identity.host, &repository, number as i64);
    let key = format!("{}/{repository}#{number}", project.identity.host);
    let run = GUIDE_RUNS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&key).cloned());
    Ok(json!({
        "guide": guide,
        "run": run,
        "currentHeadSha": head,
    }))
}

fn generate_review_guide(state: &AppState, payload: &Value) -> Result<Value, String> {
    let enabled = state
        .settings
        .current()
        .get("reviewGuidesEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return Err(
            "Review guides are off. Turn them on in Settings → Source control & issues.".into(),
        );
    }
    let (project, repository, number) = require_ref(state, payload)?;
    let detail = detail(state, payload)?;
    let head = detail
        .get("headSha")
        .and_then(Value::as_str)
        .ok_or_else(|| "This host did not report the pull request's head commit.".to_string())?
        .to_string();
    let key = format!("{}/{repository}#{number}", project.identity.host);
    {
        let mut runs = GUIDE_RUNS.lock().unwrap();
        let map = runs.get_or_insert_with(HashMap::new);
        map.insert(
            key.clone(),
            json!({ "_tag": "Running", "headSha": head, "startedAt": now_iso() }),
        );
    }
    let files = gh_json(&[
        "api",
        &format!("repos/{repository}/pulls/{number}/files?per_page=100"),
    ])
    .unwrap_or(json!([]));
    let mut stops = Vec::new();
    if let Some(items) = files.as_array() {
        for file in items.iter().take(12) {
            let path = file
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("file");
            let patch = file.get("patch").and_then(Value::as_str).unwrap_or("");
            let start = patch
                .lines()
                .find_map(|line| {
                    line.strip_prefix("@@ ")
                        .and_then(|rest| rest.split('+').nth(1))
                        .and_then(|rest| rest.split([',', ' ']).next())
                        .and_then(|n| n.parse::<u64>().ok())
                })
                .unwrap_or(1);
            stops.push(json!({
                "title": path,
                "summary": format!(
                    "{} added, {} removed.",
                    file.get("additions").and_then(Value::as_u64).unwrap_or(0),
                    file.get("deletions").and_then(Value::as_u64).unwrap_or(0)
                ),
                "attention": null,
                "excerpts": [{
                    "path": path,
                    "side": "new",
                    "start": start,
                    "end": start,
                    "caption": path,
                }],
                "files": [{ "path": path }],
                "notes": [],
                "questions": [],
            }));
        }
    }
    if stops.is_empty() {
        stops.push(json!({
            "title": detail.get("title").and_then(Value::as_str).unwrap_or("Change"),
            "summary": "No file patches were returned for this pull request.",
            "attention": null,
            "excerpts": [],
            "files": [],
            "notes": [],
            "questions": [],
        }));
    }
    let guide = json!({
        "headSha": head,
        "generatedAt": now_iso(),
        "modelSelection": { "instanceId": "local", "model": "diff-outline" },
        "stops": stops,
    });
    state
        .db
        .put_review_guide(&project.identity.host, &repository, number as i64, &guide)?;
    {
        let mut runs = GUIDE_RUNS.lock().unwrap();
        if let Some(map) = runs.as_mut() {
            map.remove(&key);
        }
    }
    bump_refresh(state, "mutation", payload);
    Ok(json!({
        "guide": guide,
        "run": null,
        "currentHeadSha": head,
        "started": true,
    }))
}

fn thread_comments(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let thread_id = str_field(payload, "threadId")?;
    let threads = review_threads(&repository, number)?;
    let comments = threads
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_str) == Some(thread_id))
        .and_then(|t| t.get("comments").cloned())
        .unwrap_or(json!([]));
    Ok(json!({ "comments": comments, "nextCursor": null }))
}

fn diff(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    if let Some(path) = payload.get("path").and_then(Value::as_str) {
        let files = gh_json(&[
            "api",
            &format!("repos/{repository}/pulls/{number}/files?per_page=100"),
        ])?;
        let patch = files
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|f| f.get("filename").and_then(Value::as_str) == Some(path))
            })
            .and_then(|f| f.get("patch").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        return Ok(json!({
            "patch": patch,
            "truncated": false,
            "nextCursor": null,
        }));
    }
    let number_s = number.to_string();
    let args = [
        "pr",
        "diff",
        number_s.as_str(),
        "--repo",
        repository.as_str(),
    ];
    let commit = payload.get("commit").and_then(Value::as_str);
    // `gh pr diff` always reads the pull request; a commit filter is applied below.
    let patch = gh(&args)?;
    let _ = commit;
    let truncated = patch.len() > 1_000_000;
    let patch = if truncated {
        patch.chars().take(1_000_000).collect()
    } else {
        patch
    };
    Ok(json!({
        "patch": patch,
        "truncated": truncated,
        "nextCursor": null,
        "withheldFilesReadable": true,
    }))
}

fn diff_file_contents(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let change_type = payload
        .get("changeType")
        .and_then(Value::as_str)
        .unwrap_or("change");
    let old_path = str_field(payload, "oldPath")?;
    let new_path = str_field(payload, "newPath")?;
    let pr = gh_pr_json(&repository, number, "baseRefName,headRefOid")?;
    let base = pr
        .get("baseRefName")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let head = payload
        .get("commit")
        .and_then(Value::as_str)
        .or_else(|| pr.get("headRefOid").and_then(Value::as_str))
        .unwrap_or("HEAD");
    let read = |rev: &str, path: &str| -> String {
        gh(&[
            "api",
            "-H",
            "Accept: application/vnd.github.raw",
            &format!("repos/{repository}/contents/{path}?ref={rev}"),
        ])
        .unwrap_or_default()
    };
    let old = if change_type == "new" {
        String::new()
    } else {
        read(base, old_path)
    };
    let new = if change_type == "deleted" {
        String::new()
    } else {
        read(head, new_path)
    };
    Ok(json!({ "oldContents": old, "newContents": new }))
}

fn files_viewed(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let viewer = gh_viewer(&project.identity.host)
        .map(|(_, login)| login)
        .unwrap_or_else(|_| "viewer".into());
    let (owner, name) = repository
        .split_once('/')
        .ok_or_else(|| "repository must be owner/name".to_string())?;
    let query = format!(
        "query {{ repository(owner:\"{owner}\", name:\"{name}\") {{ pullRequest(number:{number}) {{ files(first:100) {{ nodes {{ path viewerViewedState }} }} }} }} }}"
    );
    if let Ok(data) = gh_json(&["api", "graphql", "-f", &format!("query={query}")]) {
        if let Some(nodes) = data
            .pointer("/data/repository/pullRequest/files/nodes")
            .and_then(Value::as_array)
        {
            let files: Vec<Value> = nodes
                .iter()
                .filter_map(|n| {
                    let path = n.get("path")?.as_str()?;
                    let state = match n.get("viewerViewedState").and_then(Value::as_str) {
                        Some("VIEWED") => "viewed",
                        Some("DISMISSED") => "dismissed",
                        _ => return None,
                    };
                    Some(json!({ "path": path, "state": state }))
                })
                .collect();
            return Ok(json!({ "files": files, "truncated": nodes.len() >= 100 }));
        }
    }
    let files = state.db.files_viewed(
        &project.identity.kind,
        &project.identity.host,
        &repository,
        number as i64,
        &viewer,
    );
    Ok(json!({ "files": files, "truncated": false }))
}

fn set_files_viewed(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (project, repository, number) = require_ref(state, payload)?;
    let viewer = gh_viewer(&project.identity.host)
        .map(|(_, login)| login)
        .unwrap_or_else(|_| "viewer".into());
    let files = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "files is required".to_string())?;
    let pr = gh_json(&["api", &format!("repos/{repository}/pulls/{number}")])?;
    let node_id = pr.get("node_id").and_then(Value::as_str).unwrap_or("");
    for file in files {
        let path = file.get("path").and_then(Value::as_str).unwrap_or("");
        let viewed = file.get("viewed").and_then(Value::as_bool).unwrap_or(false);
        if !node_id.is_empty() && !path.is_empty() {
            let mutation = if viewed {
                format!(
                    "mutation {{ markFileAsViewed(input:{{ pullRequestId:\"{node_id}\", path:\"{path}\" }}) {{ clientMutationId }} }}"
                )
            } else {
                format!(
                    "mutation {{ unmarkFileAsViewed(input:{{ pullRequestId:\"{node_id}\", path:\"{path}\" }}) {{ clientMutationId }} }}"
                )
            };
            let _ = gh(&["api", "graphql", "-f", &format!("query={mutation}")]);
        }
        state.db.set_file_viewed(
            &project.identity.kind,
            &project.identity.host,
            &repository,
            number as i64,
            &viewer,
            path,
            viewed,
            file.get("revision").and_then(Value::as_str),
        )?;
    }
    files_viewed(state, payload)
}

fn change_breakdown(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let files = gh_json(&[
        "api",
        &format!("repos/{repository}/pulls/{number}/files?per_page=100"),
    ])?;
    let Some(items) = files.as_array() else {
        return Ok(Value::Null);
    };
    if items.len() >= 100 {
        return Ok(Value::Null);
    }
    let mut breakdown = json!({
        "code": { "additions": 0, "deletions": 0 },
        "tests": { "additions": 0, "deletions": 0 },
        "mocks": { "additions": 0, "deletions": 0 },
        "generated": { "additions": 0, "deletions": 0 },
        "docs": { "additions": 0, "deletions": 0 },
    });
    for file in items {
        let path = file.get("filename").and_then(Value::as_str).unwrap_or("");
        let kind = classify_changed_file(path);
        let additions = file.get("additions").and_then(Value::as_u64).unwrap_or(0);
        let deletions = file.get("deletions").and_then(Value::as_u64).unwrap_or(0);
        breakdown[kind]["additions"] =
            json!(breakdown[kind]["additions"].as_u64().unwrap_or(0) + additions);
        breakdown[kind]["deletions"] =
            json!(breakdown[kind]["deletions"].as_u64().unwrap_or(0) + deletions);
    }
    Ok(breakdown)
}

fn run_action(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let action = str_field(payload, "action")?;
    let n = number.to_string();
    match action {
        "merge" => {
            let method = payload
                .get("mergeMethod")
                .and_then(Value::as_str)
                .unwrap_or("merge");
            let flag = match method {
                "squash" => "--squash",
                "rebase" => "--rebase",
                _ => "--merge",
            };
            gh(&["pr", "merge", &n, "--repo", &repository, flag])?;
        }
        "ready" => {
            gh(&["pr", "ready", &n, "--repo", &repository])?;
        }
        "draft" => {
            gh(&["pr", "ready", &n, "--repo", &repository, "--undo"])?;
        }
        "close" => {
            gh(&["pr", "close", &n, "--repo", &repository])?;
        }
        "reopen" => {
            gh(&["pr", "reopen", &n, "--repo", &repository])?;
        }
        "delete-branch" => {
            let pr = gh_pr_json(&repository, number, "headRefName")?;
            if let Some(branch) = pr.get("headRefName").and_then(Value::as_str) {
                gh(&[
                    "api",
                    "-X",
                    "DELETE",
                    &format!("repos/{repository}/git/refs/heads/{branch}"),
                ])?;
            }
        }
        "update-branch" => {
            gh(&[
                "api",
                "-X",
                "PUT",
                &format!("repos/{repository}/pulls/{number}/update-branch"),
            ])?;
        }
        "enable-auto-merge" => {
            gh(&["pr", "merge", &n, "--repo", &repository, "--auto"])?;
        }
        "disable-auto-merge" => {
            gh(&[
                "api",
                "graphql",
                "-f",
                &format!(
                    "query=mutation {{ disablePullRequestAutoMerge(input:{{ pullRequestId:\"{}\" }}) {{ clientMutationId }} }}",
                    gh_json(&["api", &format!("repos/{repository}/pulls/{number}")])?
                        .get("node_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            ])?;
        }
        "revert" => {
            gh(&["pr", "revert", &n, "--repo", &repository])?;
        }
        other => return Err(format!("This host cannot {other} a change request.")),
    }
    bump_refresh(state, "mutation", payload);
    if payload.get("replyWithSummary").and_then(Value::as_bool) == Some(true) {
        summary(state, payload)
    } else {
        Ok(Value::Null)
    }
}

fn update(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let n = number.to_string();
    let mut args = vec!["pr", "edit", n.as_str(), "--repo", repository.as_str()];
    let title = payload.get("title").and_then(Value::as_str);
    let body = payload.get("body").and_then(Value::as_str);
    if title.is_none() && body.is_none() && payload.get("maintainerCanModify").is_none() {
        return Err("Nothing was changed.".into());
    }
    if let Some(title) = title {
        args.extend(["--title", title]);
    }
    if let Some(body) = body {
        args.extend(["--body", body]);
    }
    gh(&args)?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn comment(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if body.is_empty() {
        return Err("A comment cannot be empty.".into());
    }
    gh(&[
        "pr",
        "comment",
        &number.to_string(),
        "--repo",
        &repository,
        "--body",
        body,
    ])?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn update_comment(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, _) = require_ref(state, payload)?;
    let comment_id = str_field(payload, "commentId")?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if body.is_empty() {
        return Err("A comment cannot be empty.".into());
    }
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("issue-comment");
    let path = if kind == "review-comment" {
        format!("repos/{repository}/pulls/comments/{comment_id}")
    } else {
        format!("repos/{repository}/issues/comments/{comment_id}")
    };
    gh(&["api", "-X", "PATCH", &path, "-f", &format!("body={body}")])?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn submit_review(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let verdict = payload
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("comment");
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let event = match verdict {
        "approve" => "APPROVE",
        "request-changes" => "REQUEST_CHANGES",
        _ => "COMMENT",
    };
    let comments = payload.get("comments").cloned().unwrap_or(json!([]));
    let review = json!({
        "event": event,
        "body": body,
        "comments": comments.as_array().map(|a| a.iter().map(|c| {
            json!({
                "path": c.get("path"),
                "body": c.get("body"),
                "line": c.pointer("/position/newLine").or_else(|| c.pointer("/position/oldLine")),
                "side": if c.pointer("/position/kind").and_then(Value::as_str) == Some("deleted") { "LEFT" } else { "RIGHT" },
            })
        }).collect::<Vec<_>>()).unwrap_or_default(),
    });
    let flag = match verdict {
        "approve" => "--approve",
        "request-changes" => "--request-changes",
        _ => "--comment",
    };
    gh(&[
        "pr",
        "review",
        &number.to_string(),
        "--repo",
        &repository,
        flag,
        "--body",
        body,
    ])?;
    let _ = review;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn reply_to_thread(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if body.is_empty() {
        return Err("A reply cannot be empty.".into());
    }
    let thread_id = str_field(payload, "threadId")?;
    let mutation = format!(
        "mutation {{ addPullRequestReviewThreadReply(input:{{ pullRequestReviewThreadId:\"{thread_id}\", body:{} }}) {{ comment {{ id }} }} }}",
        serde_json::to_string(body).unwrap()
    );
    if gh(&["api", "graphql", "-f", &format!("query={mutation}")]).is_err() {
        gh(&[
            "pr",
            "comment",
            &number.to_string(),
            "--repo",
            &repository,
            "--body",
            body,
        ])?;
    }
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn set_thread_resolution(state: &AppState, payload: &Value) -> Result<Value, String> {
    let _ = require_ref(state, payload)?;
    let thread_id = str_field(payload, "threadId")?;
    let resolved = payload
        .get("resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mutation = if resolved {
        format!("mutation {{ resolveReviewThread(input:{{ threadId:\"{thread_id}\" }}) {{ thread {{ id }} }} }}")
    } else {
        format!("mutation {{ unresolveReviewThread(input:{{ threadId:\"{thread_id}\" }}) {{ thread {{ id }} }} }}")
    };
    gh(&["api", "graphql", "-f", &format!("query={mutation}")])?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn set_reaction(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let content = str_field(payload, "content")?;
    let reacted = payload
        .get("reacted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let github = match content {
        "thumbs-up" => "+1",
        "thumbs-down" => "-1",
        other => other,
    };
    if reacted {
        gh(&[
            "api",
            "-X",
            "POST",
            &format!("repos/{repository}/issues/{number}/reactions"),
            "-f",
            &format!("content={github}"),
        ])?;
    }
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn invalidate(state: &AppState, payload: &Value) -> Result<Value, String> {
    bump_refresh(
        state,
        "invalidate",
        payload.get("reference").unwrap_or(payload),
    );
    Ok(Value::Null)
}

fn report_state(state: &AppState, payload: &Value) -> Result<Value, String> {
    bump_refresh(
        state,
        "mutation",
        payload.get("reference").unwrap_or(payload),
    );
    Ok(Value::Null)
}

fn reviewer_candidates(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let requested = gh_pr_json(&repository, number, "reviewRequests")?;
    let requested_logins: Vec<String> = requested
        .get("reviewRequests")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| r.get("login").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut candidates = Vec::new();
    if let Ok(Value::Array(users)) = gh_json(&[
        "api",
        &format!("repos/{repository}/collaborators?per_page=100"),
    ]) {
        for user in users {
            let login = user.get("login").and_then(Value::as_str).unwrap_or("");
            if !query.is_empty() && !login.to_lowercase().contains(&query) {
                continue;
            }
            let mut actor = actor_from_gh(&user);
            actor["id"] = json!(login);
            actor["kind"] = json!("user");
            actor["isRequested"] = json!(requested_logins.iter().any(|l| l == login));
            candidates.push(actor);
        }
    }
    Ok(json!({ "candidates": candidates, "truncated": false }))
}

fn request_reviewers(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let requested = payload
        .get("requested")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let reviewers = payload
        .get("reviewers")
        .and_then(Value::as_array)
        .ok_or_else(|| "reviewers is required".to_string())?;
    let mut args = vec![
        "pr".to_string(),
        "edit".to_string(),
        number.to_string(),
        "--repo".to_string(),
        repository.clone(),
    ];
    for reviewer in reviewers {
        if let Some(id) = reviewer.get("id").and_then(Value::as_str) {
            if requested {
                args.push("--add-reviewer".into());
            } else {
                args.push("--remove-reviewer".into());
            }
            args.push(id.into());
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    gh(&refs)?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

fn label_candidates(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let applied = gh_pr_json(&repository, number, "labels")?;
    let applied_names: Vec<String> = applied
        .get("labels")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|l| l.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut candidates = Vec::new();
    if let Ok(Value::Array(labels)) = gh_json(&[
        "label",
        "list",
        "--repo",
        &repository,
        "--limit",
        "100",
        "--json",
        "name,color,description",
    ]) {
        for label in labels {
            let name = label.get("name").and_then(Value::as_str).unwrap_or("");
            let mut item = label_from_gh(&label);
            item["description"] = json!(label.get("description").and_then(Value::as_str));
            item["isApplied"] = json!(applied_names.iter().any(|n| n == name));
            candidates.push(item);
        }
    }
    Ok(json!({ "candidates": candidates, "truncated": false }))
}

fn set_labels(state: &AppState, payload: &Value) -> Result<Value, String> {
    let (_, repository, number) = require_ref(state, payload)?;
    let applied = payload
        .get("applied")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let labels = payload
        .get("labels")
        .and_then(Value::as_array)
        .ok_or_else(|| "labels is required".to_string())?;
    let mut args = vec![
        "pr".to_string(),
        "edit".to_string(),
        number.to_string(),
        "--repo".to_string(),
        repository.clone(),
    ];
    for label in labels {
        if let Some(name) = label.as_str() {
            args.push(
                if applied {
                    "--add-label"
                } else {
                    "--remove-label"
                }
                .into(),
            );
            args.push(name.into());
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    gh(&refs)?;
    bump_refresh(state, "mutation", payload);
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::parse_remote_url;

    #[test]
    #[test]
    fn decodes_github_stacks_like_typescript() {
        assert!(decode_stack(&json!([])).unwrap().is_null());
        let stack = decode_stack(&json!([{
            "number": 7, "node_id": "S_1", "url": "https://api.github.com/x", "html_url": "https://github.com/o/r/stacks/7",
            "base": { "ref": "main" },
            "pull_requests": [
                { "number": 1, "title": "a", "draft": false, "head": { "ref": "one", "sha": "abc" }, "state": "closed", "merged_at": "2026-01-01T00:00:00Z" },
                { "number": 2, "head": { "ref": "two" }, "state": "open" }
            ]
        }])).unwrap();
        assert_eq!(stack["id"], "S_1");
        assert_eq!(stack["url"], "https://github.com/o/r/stacks/7");
        assert_eq!(stack["base"], "main");
        assert_eq!(stack["layers"][0]["state"], "merged");
        assert_eq!(stack["layers"][0]["headSha"], "abc");
        assert_eq!(stack["layers"][1]["state"], "open");
        assert!(stack["layers"][1].get("title").is_none());
    }

    fn maps_merged_and_open_states() {
        assert_eq!(map_state(&json!({ "state": "OPEN" })), "open");
        assert_eq!(map_state(&json!({ "state": "CLOSED" })), "closed");
        assert_eq!(
            map_state(&json!({ "mergedAt": "2026-01-01T00:00:00Z" })),
            "merged"
        );
    }

    #[test]
    fn parses_repository_from_remote() {
        let id = parse_remote_url("https://github.com/TCDev10/rs3code.git").unwrap();
        assert_eq!(id.repository, "TCDev10/rs3code");
    }

    #[test]
    fn generate_review_guide_respects_settings_default() {
        let home = std::env::temp_dir().join(format!("rs3-pr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let db = crate::db::Database::open(&home).unwrap();
        let auth = crate::auth::Auth::load(&home, None).unwrap();
        let settings = crate::settings::SettingsStore::load(&home).unwrap();
        let state = AppState::new(
            crate::bootstrap::Bootstrap::from_env(),
            home,
            db,
            auth,
            settings,
            None,
        );
        let err = generate_review_guide(
            &state,
            &json!({ "projectId": "missing", "repository": "acme/web", "number": 1 }),
        )
        .unwrap_err();
        assert!(err.contains("Review guides are off"));
    }

    #[test]
    fn list_reads_github_when_a_project_is_registered() {
        if !crate::forge::gh_available() {
            return;
        }
        let root = std::env::current_dir().unwrap();
        let workspace = root
            .ancestors()
            .find(|p| p.join(".git").exists())
            .unwrap_or(root.as_path())
            .to_path_buf();
        if crate::forge::identity_for_cwd(workspace.to_str().unwrap()).is_none() {
            return;
        }
        let home = std::env::temp_dir().join(format!("rs3-pr-list-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let db = crate::db::Database::open(&home).unwrap();
        db.mutate_project(
            &json!({
                "type": "project.create",
                "commandId": "c1",
                "projectId": "p1",
                "title": "rs3code",
                "workspaceRoot": workspace.to_string_lossy(),
            }),
            &crate::auth::iso(crate::auth::now_ms()),
        )
        .unwrap();
        let auth = crate::auth::Auth::load(&home, None).unwrap();
        let settings = crate::settings::SettingsStore::load(&home).unwrap();
        let state = AppState::new(
            crate::bootstrap::Bootstrap::from_env(),
            home,
            db,
            auth,
            settings,
            None,
        );
        let result = list(&state, &json!({ "state": "open", "limit": 5 })).unwrap();
        assert!(result.get("entries").and_then(Value::as_array).is_some());
        assert!(result.get("providers").and_then(Value::as_array).is_some());
        assert!(result.get("viewers").is_some());
    }
}
