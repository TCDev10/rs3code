//! Issue RPCs and standalone tracker connections (Linear, Jira).

use crate::forge::{
    actor_from_gh, gh, gh_available, gh_json, gh_viewer, http_json, identity_for_cwd,
    label_from_gh, now_iso, secrets_dir,
};
use crate::state::AppState;
use serde_json::{json, Map, Value};
use std::path::Path;

pub fn is_method(method: &str) -> bool {
    method.starts_with("issues.") || method.starts_with("issueTrackers.")
}

pub fn handle(state: &AppState, method: &str, payload: &Value) -> Result<Value, String> {
    handle_issue(state, method, payload)
}

/// Tracker connection RPCs, with their typed connection errors.
pub fn handle_tracker(
    state: &AppState,
    method: &str,
    payload: &Value,
) -> Option<Result<Value, ConnError>> {
    match method {
        "issueTrackers.list" => Some(trackers_list(state)),
        "issueTrackers.connect" => Some(trackers_connect(state, payload)),
        "issueTrackers.bindProject" => Some(trackers_bind(state, payload)),
        _ => None,
    }
}

pub fn handle_issue(state: &AppState, method: &str, payload: &Value) -> Result<Value, String> {
    match method {
        "issues.list" => list(state, payload),
        "issues.detail" => detail(state, payload),
        "issues.linkedThreads" => linked_threads(state, payload),
        "issues.comments" => comments(state, payload),
        "issues.templates" => templates(state, payload),
        "issues.candidates" => candidates(state, payload),
        "issues.create" => create(state, payload),
        "issues.comment" => comment(state, payload),
        "issues.update" => update(state, payload),
        "issues.setState" => set_state(state, payload),
        "issues.react" => react(state, payload),
        "issues.summaries" => {
            validate_summary_keys(payload)?;
            Err("Issue tracker does not support summaries.".into())
        }
        other => Err(format!("{other} is not an issue method")),
    }
}

pub fn validate_summary_keys(payload: &Value) -> Result<Vec<String>, String> {
    let keys = payload["keys"]
        .as_array()
        .ok_or_else(|| "Expected 1 to 64 issue keys".to_owned())?;
    if !(1..=64).contains(&keys.len()) {
        return Err("Expected 1 to 64 issue keys".to_owned());
    }
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(trimmed) = key.as_str().map(str::trim) else {
            return Err("Expected 1 to 64 issue keys".to_owned());
        };
        if trimmed.is_empty() || trimmed.encode_utf16().count() > 128 {
            return Err("Expected 1 to 64 issue keys".to_owned());
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

fn str_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

fn github_capabilities() -> Value {
    json!({
        "create": true,
        "edit": true,
        "comment": true,
        "labels": true,
        "assignees": true,
        "reactions": true,
        "templates": true,
        "linkedPullRequests": true,
        "events": true,
        "search": true,
    })
}

fn linear_capabilities() -> Value {
    github_capabilities()
}

fn viewer_permissions() -> Value {
    json!({
        "setState": true,
        "comment": true,
        "edit": true,
        "labels": true,
        "assignees": true,
    })
}

fn issue_state(closed: bool, name: &str) -> Value {
    json!({
        "category": if closed { "closed" } else { "open" },
        "name": name,
    })
}

struct Scope {
    project: Value,
    tracker: String,
    host: String,
    scope: String,
}

fn project_scope(state: &AppState, payload: &Value) -> Result<Scope, String> {
    let project_id = str_field(payload, "projectId")?;
    let project = state
        .db
        .project(project_id)
        .ok_or_else(|| format!("project {project_id} not found"))?;
    let tracker = payload
        .get("tracker")
        .and_then(Value::as_str)
        .unwrap_or("github")
        .to_string();
    if tracker == "linear" || tracker == "jira" {
        let binding = state.db.issue_tracker_binding(project_id);
        let scope = payload
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                binding
                    .as_ref()
                    .and_then(|b| b.get("scope").and_then(Value::as_str).map(str::to_string))
            })
            .ok_or_else(|| "This project is not bound to that tracker.".to_string())?;
        let host = payload
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or(if tracker == "linear" {
                "linear.app"
            } else {
                "atlassian.net"
            })
            .to_string();
        return Ok(Scope {
            project,
            tracker,
            host,
            scope,
        });
    }
    let root = project
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .ok_or_else(|| "project has no workspace root".to_string())?;
    let identity = identity_for_cwd(root)
        .ok_or_else(|| "Issues cannot be browsed for this project yet.".to_string())?;
    if identity.kind != "github" {
        return Err("Issues cannot be browsed for this project yet.".into());
    }
    if !gh_available() {
        return Err("The tool this tracker is read through is not installed or set up.".into());
    }
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or(&identity.repository)
        .to_string();
    Ok(Scope {
        project,
        tracker: "github".into(),
        host: identity.host,
        scope,
    })
}

fn gh_issue(scope: &str, key: &str) -> Result<Value, String> {
    gh_json(&[
        "issue",
        "view",
        key,
        "--repo",
        scope,
        "--json",
        "number,title,body,url,author,state,createdAt,updatedAt,closedAt,assignees,labels,comments",
    ])
}

fn summary_from_gh(scope: &Scope, issue: &Value) -> Value {
    let number = issue
        .get("number")
        .map(|v| v.to_string().trim_matches('"').to_string())
        .unwrap_or_else(|| "0".into());
    let closed = matches!(
        issue.get("state").and_then(Value::as_str),
        Some("CLOSED") | Some("closed")
    );
    json!({
        "tracker": scope.tracker,
        "host": scope.host,
        "scope": scope.scope,
        "key": number,
        "displayKey": format!("#{number}"),
        "title": issue.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "url": issue.get("url"),
        "author": actor_from_gh(issue.get("author").unwrap_or(&Value::Null)),
        "state": issue_state(closed, if closed { "Closed" } else { "Open" }),
        "createdAt": issue.get("createdAt"),
        "updatedAt": issue.get("updatedAt"),
        "closedAt": issue.get("closedAt"),
        "assignees": issue.get("assignees").and_then(Value::as_array).map(|a| a.iter().map(actor_from_gh).collect::<Vec<_>>()).unwrap_or_default(),
        "labels": issue.get("labels").and_then(Value::as_array).map(|a| a.iter().map(label_from_gh).collect::<Vec<_>>()).unwrap_or_default(),
        "commentCount": issue.get("comments").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
        "projectId": scope.project.get("id"),
        "projectTitle": scope.project.get("title"),
    })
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
        .clamp(1, 200);
    let query = payload.get("query").and_then(Value::as_str);
    let involvement = payload
        .get("involvement")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let exclude: Vec<String> = payload
        .get("excludeProjectIds")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let host_filter = payload.get("host").and_then(Value::as_str);
    let projects: Vec<Value> = if let Some(id) = payload.get("projectId").and_then(Value::as_str) {
        state.db.project(id).into_iter().collect()
    } else {
        state.db.projects()
    };
    let mut viewers = Map::new();
    let mut trackers = Vec::new();
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut scopes = Vec::new();

    for project in projects {
        let project_id = project.get("id").and_then(Value::as_str).unwrap_or("");
        if exclude.iter().any(|id| id == project_id) {
            continue;
        }
        let root = project
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(identity) = identity_for_cwd(root) else {
            continue;
        };
        if let Some(host) = host_filter {
            if identity.host != host {
                continue;
            }
        }
        scopes.push(json!({
            "projectId": project_id,
            "tracker": identity.kind,
            "host": identity.host,
            "scope": identity.repository,
        }));
        if identity.kind != "github" {
            errors.push(json!({
                "projectId": project_id,
                "projectTitle": project.get("title"),
                "message": "Issues cannot be browsed for this project yet.",
            }));
            continue;
        }
        match gh_viewer(&identity.host) {
            Ok((_, login)) => {
                viewers.insert(identity.host.clone(), json!(login));
            }
            Err(e) => {
                errors.push(json!({
                    "projectId": project_id,
                    "projectTitle": project.get("title"),
                    "message": e,
                }));
                continue;
            }
        }
        trackers.push(json!({
            "tracker": "github",
            "host": identity.host,
            "projectCount": 1,
            "capabilities": github_capabilities(),
            "configured": true,
            "detail": null,
        }));
        let mut args = vec![
            "issue".to_string(),
            "list".to_string(),
            "--repo".to_string(),
            identity.repository.clone(),
            "--limit".to_string(),
            limit.to_string(),
            "--json".to_string(),
            "number,title,url,author,state,createdAt,updatedAt,closedAt,assignees,labels,comments"
                .to_string(),
        ];
        match state_filter {
            "closed" => {
                args.push("--state".into());
                args.push("closed".into());
            }
            "all" => {
                args.push("--state".into());
                args.push("all".into());
            }
            _ => {
                args.push("--state".into());
                args.push("open".into());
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
        if involvement == "assigned" {
            args.push("--assignee".into());
            args.push("@me".into());
        }
        if let Some(assignee) = payload.get("assignee").and_then(Value::as_str) {
            args.push("--assignee".into());
            args.push(assignee.into());
        }
        if let Some(labels) = payload.get("labels").and_then(Value::as_array) {
            for label in labels {
                if let Some(name) = label.as_str() {
                    args.push("--label".into());
                    args.push(name.into());
                }
            }
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match gh_json(&refs) {
            Ok(Value::Array(issues)) => {
                let scope = Scope {
                    project: project.clone(),
                    tracker: "github".into(),
                    host: identity.host,
                    scope: identity.repository,
                };
                for issue in issues {
                    entries.push(summary_from_gh(&scope, &issue));
                }
            }
            Ok(_) => {}
            Err(e) => errors.push(json!({
                "projectId": project_id,
                "projectTitle": project.get("title"),
                "message": e,
            })),
        }

        if let Some(binding) = state.db.issue_tracker_binding(project_id) {
            if binding.get("tracker").and_then(Value::as_str) == Some("linear") {
                if let Ok(linear_entries) = list_linear(state, &project, &binding, payload) {
                    entries.extend(linear_entries);
                }
            }
        }
    }

    let sort = payload
        .get("sort")
        .and_then(Value::as_str)
        .unwrap_or("updated");
    let key = if sort == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    entries.sort_by(|a, b| {
        b.get(key)
            .and_then(Value::as_str)
            .cmp(&a.get(key).and_then(Value::as_str))
    });
    Ok(json!({
        "viewers": viewers,
        "trackers": trackers,
        "entries": entries,
        "errors": errors,
        "nextCursors": {},
        "scopes": scopes,
    }))
}

fn linear_token(state: &AppState) -> Option<String> {
    read_secret(&state.t3_home, "linear", None)
}

fn secret_name(tracker: &str, account_id: Option<&str>) -> String {
    let kind = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        tracker.as_bytes(),
    );
    match account_id {
        Some(id) => format!("issue-tracker-{kind}-account-{id}-token"),
        None => format!("issue-tracker-{kind}-token"),
    }
}

fn read_secret(t3_home: &Path, tracker: &str, account_id: Option<&str>) -> Option<String> {
    let path = secrets_dir(t3_home).join(format!("{}.bin", secret_name(tracker, account_id)));
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return v.get("token").and_then(Value::as_str).map(str::to_string);
    }
    Some(text)
}

fn linear_graphql(token: &str, query: &str, variables: Value) -> Result<Value, String> {
    let body = json!({ "query": query, "variables": variables }).to_string();
    let auth = format!("Bearer {token}");
    let data = http_json(
        "POST",
        "https://api.linear.app/graphql",
        &[("Authorization", auth.as_str())],
        Some(&body),
    )?;
    if let Some(errors) = data.get("errors") {
        return Err(errors.to_string());
    }
    Ok(data.get("data").cloned().unwrap_or(Value::Null))
}

fn list_linear(
    state: &AppState,
    project: &Value,
    binding: &Value,
    payload: &Value,
) -> Result<Vec<Value>, String> {
    let token = linear_token(state)
        .ok_or_else(|| "This tracker has no working credentials.".to_string())?;
    let scope = binding.get("scope").and_then(Value::as_str).unwrap_or("");
    let data = linear_graphql(
        &token,
        "query($key: String!) { team(id: $key) { issues(first: 50) { nodes { identifier title url createdAt updatedAt completedAt state { name type } assignee { displayName } labels { nodes { name color } } } } } }",
        json!({ "key": scope }),
    );
    // Linear team lookup by key uses teams filter.
    let data = match data {
        Ok(v) if v.pointer("/team/issues/nodes").is_some() => v,
        _ => linear_graphql(
            &token,
            "query($key: String!) { teams(filter: { key: { eq: $key } }) { nodes { issues(first: 50) { nodes { identifier title url createdAt updatedAt completedAt state { name type } assignee { displayName name } creator { displayName } labels { nodes { name color } } comments { nodes { id } } } } } } }",
            json!({ "key": scope }),
        )?,
    };
    let nodes = data
        .pointer("/teams/nodes/0/issues/nodes")
        .or_else(|| data.pointer("/team/issues/nodes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let state_filter = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open");
    Ok(nodes
        .into_iter()
        .filter(|issue| {
            let closed = matches!(
                issue.pointer("/state/type").and_then(Value::as_str),
                Some("completed") | Some("canceled") | Some("duplicate")
            );
            match state_filter {
                "closed" => closed,
                "all" => true,
                _ => !closed,
            }
        })
        .map(|issue| {
            let closed = matches!(
                issue.pointer("/state/type").and_then(Value::as_str),
                Some("completed") | Some("canceled") | Some("duplicate")
            );
            let key = issue.get("identifier").and_then(Value::as_str).unwrap_or("");
            json!({
                "tracker": "linear",
                "host": "linear.app",
                "scope": scope,
                "key": key,
                "displayKey": key,
                "title": issue.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
                "url": issue.get("url"),
                "author": actor_from_gh(issue.get("creator").unwrap_or(&Value::Null)),
                "state": issue_state(closed, issue.pointer("/state/name").and_then(Value::as_str).unwrap_or(if closed { "Done" } else { "Open" })),
                "createdAt": issue.get("createdAt"),
                "updatedAt": issue.get("updatedAt"),
                "closedAt": issue.get("completedAt"),
                "assignees": [],
                "labels": issue.pointer("/labels/nodes").cloned().unwrap_or(json!([])),
                "commentCount": issue.pointer("/comments/nodes").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                "projectId": project.get("id"),
                "projectTitle": project.get("title"),
            })
        })
        .collect())
}

fn detail(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let key = str_field(payload, "key")?;
    if scope.tracker == "linear" {
        return linear_detail(state, &scope, key);
    }
    let issue = gh_issue(&scope.scope, key)?;
    let mut summary = summary_from_gh(&scope, &issue);
    let comments: Vec<Value> = issue
        .get("comments")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| {
                    json!({
                        "id": c.get("id").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_else(|| "comment".into()),
                        "author": actor_from_gh(c.get("author").unwrap_or(&Value::Null)),
                        "body": c.get("body").and_then(Value::as_str).unwrap_or(""),
                        "createdAt": c.get("createdAt").cloned().unwrap_or(json!(now_iso())),
                        "url": c.get("url"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let viewer = gh_viewer(&scope.host).ok().map(|(_, login)| login);
    summary["writable"] = json!(true);
    summary["capabilities"] = github_capabilities();
    summary["viewerPermissions"] = viewer_permissions();
    summary["states"] = json!([issue_state(false, "Open"), issue_state(true, "Closed")]);
    summary["viewer"] = json!(viewer);
    summary["body"] = json!(issue.get("body").and_then(Value::as_str).unwrap_or(""));
    summary["comments"] = json!(comments);
    summary["commentsCursor"] = Value::Null;
    summary["events"] = json!([]);
    summary["linkedPullRequests"] = json!([]);
    Ok(summary)
}

fn linear_detail(state: &AppState, scope: &Scope, key: &str) -> Result<Value, String> {
    let token = linear_token(state)
        .ok_or_else(|| "This tracker has no working credentials.".to_string())?;
    let data = linear_graphql(
        &token,
        "query($id: String!) { issue(id: $id) { identifier title description url createdAt updatedAt completedAt state { name type } creator { displayName } comments { nodes { id body createdAt user { displayName } url } } } }",
        json!({ "id": key }),
    )?;
    let issue = data.get("issue").cloned().unwrap_or(Value::Null);
    if issue.is_null() {
        return Err("Issue not found.".into());
    }
    let closed = matches!(
        issue.pointer("/state/type").and_then(Value::as_str),
        Some("completed") | Some("canceled") | Some("duplicate")
    );
    let comments: Vec<Value> = issue
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| {
                    json!({
                        "id": c.get("id"),
                        "author": { "login": c.pointer("/user/displayName").and_then(Value::as_str).unwrap_or("user"), "name": c.pointer("/user/displayName"), "avatarUrl": null },
                        "body": c.get("body").and_then(Value::as_str).unwrap_or(""),
                        "createdAt": c.get("createdAt"),
                        "url": c.get("url"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "tracker": "linear",
        "host": scope.host,
        "scope": scope.scope,
        "key": key,
        "displayKey": issue.get("identifier").and_then(Value::as_str).unwrap_or(key),
        "title": issue.get("title"),
        "url": issue.get("url"),
        "author": { "login": issue.pointer("/creator/displayName").and_then(Value::as_str).unwrap_or("user"), "name": issue.pointer("/creator/displayName"), "avatarUrl": null },
        "state": issue_state(closed, issue.pointer("/state/name").and_then(Value::as_str).unwrap_or("Open")),
        "createdAt": issue.get("createdAt"),
        "updatedAt": issue.get("updatedAt"),
        "closedAt": issue.get("completedAt"),
        "assignees": [],
        "labels": [],
        "commentCount": comments.len(),
        "projectId": scope.project.get("id"),
        "projectTitle": scope.project.get("title"),
        "writable": true,
        "capabilities": linear_capabilities(),
        "viewerPermissions": viewer_permissions(),
        "states": [issue_state(false, "Open"), issue_state(true, "Done")],
        "viewer": null,
        "body": issue.get("description").and_then(Value::as_str).unwrap_or(""),
        "comments": comments,
        "commentsCursor": null,
        "events": [],
        "linkedPullRequests": [],
    }))
}

fn linked_threads(state: &AppState, payload: &Value) -> Result<Value, String> {
    let tracker = payload
        .get("tracker")
        .and_then(Value::as_str)
        .unwrap_or("github");
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("github.com");
    let scope = str_field(payload, "scope")?;
    let key = str_field(payload, "key")?;
    Ok(json!({ "threads": state.db.linked_issue_threads(tracker, host, scope, key) }))
}

fn comments(state: &AppState, payload: &Value) -> Result<Value, String> {
    let detail = detail(state, payload)?;
    Ok(json!({
        "comments": detail.get("comments").cloned().unwrap_or(json!([])),
        "nextCursor": null,
    }))
}

fn templates(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    if scope.tracker != "github" {
        return Ok(json!({ "templates": [], "blankIssuesEnabled": true }));
    }
    let mut templates = Vec::new();
    if let Ok(Value::Array(files)) = gh_json(&[
        "api",
        &format!("repos/{}/contents/.github/ISSUE_TEMPLATE", scope.scope),
    ]) {
        for file in files {
            let name = file.get("name").and_then(Value::as_str).unwrap_or("");
            if !(name.ends_with(".md") || name.ends_with(".yml") || name.ends_with(".yaml")) {
                continue;
            }
            let body = file
                .get("download_url")
                .and_then(Value::as_str)
                .and_then(|url| crate::forge::http_json("GET", url, &[], None).ok())
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            templates.push(json!({
                "key": name,
                "name": name,
                "about": "",
                "title": "",
                "body": body,
                "labels": [],
                "assignees": [],
            }));
        }
    }
    Ok(json!({ "templates": templates, "blankIssuesEnabled": true }))
}

fn candidates(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    if scope.tracker != "github" {
        return Ok(json!({ "labels": [], "assignees": [], "truncated": false }));
    }
    let mut labels = Vec::new();
    if let Ok(Value::Array(items)) = gh_json(&[
        "label",
        "list",
        "--repo",
        &scope.scope,
        "--limit",
        "100",
        "--json",
        "name,color,description",
    ]) {
        for item in items {
            let mut label = label_from_gh(&item);
            label["description"] = json!(item.get("description").and_then(Value::as_str));
            labels.push(label);
        }
    }
    let mut assignees = Vec::new();
    if let Ok(Value::Array(items)) = gh_json(&[
        "api",
        &format!("repos/{}/assignees?per_page=100", scope.scope),
    ]) {
        for item in items {
            let login = item.get("login").and_then(Value::as_str).unwrap_or("");
            let mut actor = actor_from_gh(&item);
            actor["id"] = json!(login);
            assignees.push(actor);
        }
    }
    Ok(json!({ "labels": labels, "assignees": assignees, "truncated": false }))
}

fn create(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let title = str_field(payload, "title")?;
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    if scope.tracker == "linear" {
        let token = linear_token(state)
            .ok_or_else(|| "This tracker has no working credentials.".to_string())?;
        let data = linear_graphql(
            &token,
            "mutation($team: String!, $title: String!, $body: String!) { issueCreate(input: { teamId: $team, title: $title, description: $body }) { issue { identifier url } } }",
            json!({ "team": scope.scope, "title": title, "body": body }),
        )?;
        let issue = data
            .pointer("/issueCreate/issue")
            .cloned()
            .unwrap_or(Value::Null);
        let key = issue
            .get("identifier")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({
            "key": key,
            "displayKey": key,
            "url": issue.get("url"),
        }));
    }
    let mut args = vec![
        "issue".to_string(),
        "create".to_string(),
        "--repo".to_string(),
        scope.scope.clone(),
        "--title".to_string(),
        title.to_string(),
        "--body".to_string(),
        body.to_string(),
    ];
    if let Some(labels) = payload.get("labels").and_then(Value::as_array) {
        for label in labels {
            if let Some(name) = label.as_str() {
                args.push("--label".into());
                args.push(name.into());
            }
        }
    }
    if let Some(assignees) = payload.get("assignees").and_then(Value::as_array) {
        for assignee in assignees {
            if let Some(name) = assignee.as_str() {
                args.push("--assignee".into());
                args.push(name.into());
            }
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let url = gh(&refs)?.trim().to_string();
    let key = url.rsplit('/').next().unwrap_or("").to_string();
    Ok(json!({
        "key": key,
        "displayKey": format!("#{key}"),
        "url": url,
    }))
}

fn comment(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let key = str_field(payload, "key")?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if body.is_empty() {
        return Err("A comment cannot be empty.".into());
    }
    if scope.tracker == "linear" {
        let token = linear_token(state)
            .ok_or_else(|| "This tracker has no working credentials.".to_string())?;
        linear_graphql(
            &token,
            "mutation($id: String!, $body: String!) { commentCreate(input: { issueId: $id, body: $body }) { success } }",
            json!({ "id": key, "body": body }),
        )?;
        return Ok(Value::Null);
    }
    gh(&[
        "issue",
        "comment",
        key,
        "--repo",
        &scope.scope,
        "--body",
        body,
    ])?;
    Ok(Value::Null)
}

fn update(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let key = str_field(payload, "key")?;
    if payload.get("title").is_none()
        && payload.get("body").is_none()
        && payload.get("labels").is_none()
        && payload.get("assignees").is_none()
    {
        return Err("Nothing was changed.".into());
    }
    let mut args = vec![
        "issue".to_string(),
        "edit".to_string(),
        key.to_string(),
        "--repo".to_string(),
        scope.scope.clone(),
    ];
    if let Some(title) = payload.get("title").and_then(Value::as_str) {
        args.push("--title".into());
        args.push(title.into());
    }
    if let Some(body) = payload.get("body").and_then(Value::as_str) {
        args.push("--body".into());
        args.push(body.into());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    gh(&refs)?;
    Ok(Value::Null)
}

fn set_state(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let key = str_field(payload, "key")?;
    let state_name = str_field(payload, "state")?.to_lowercase();
    if state_name.contains("close") || state_name == "done" {
        gh(&["issue", "close", key, "--repo", &scope.scope])?;
    } else {
        gh(&["issue", "reopen", key, "--repo", &scope.scope])?;
    }
    Ok(Value::Null)
}

fn react(state: &AppState, payload: &Value) -> Result<Value, String> {
    let scope = project_scope(state, payload)?;
    let key = str_field(payload, "key")?;
    let content = str_field(payload, "content")?;
    let github = match content {
        "thumbs-up" => "+1",
        "thumbs-down" => "-1",
        other => other,
    };
    if payload.get("reacted").and_then(Value::as_bool) != Some(false) {
        gh(&[
            "api",
            "-X",
            "POST",
            &format!("repos/{}/issues/{key}/reactions", scope.scope),
            "-f",
            &format!("content={github}"),
        ])?;
    }
    Ok(Value::Null)
}

// ---- Standalone tracker connections (Linear, Jira), matching TS IssueTrackerConnections. ----

/// A tracker connection failure, sent as a typed IssueTrackerConnectionError like the TS server.
#[derive(Debug)]
pub struct ConnError {
    tracker: String,
    reason: &'static str,
    detail: String,
}

impl ConnError {
    fn new(tracker: &str, reason: &'static str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let detail = if detail.trim().is_empty() {
            "The issue tracker request failed.".to_string()
        } else {
            detail
        };
        Self {
            tracker: tracker.to_string(),
            reason,
            detail,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "_tag": "IssueTrackerConnectionError",
            "tracker": self.tracker,
            "reason": self.reason,
            "detail": self.detail,
        })
    }
}

impl From<String> for ConnError {
    fn from(detail: String) -> Self {
        ConnError::new("linear", "failed", detail)
    }
}

/// A tracker call failure; unauthenticated refusals reject the credential on connect.
#[derive(Debug)]
struct ProbeError {
    unauthenticated: bool,
    detail: String,
}

impl ProbeError {
    fn failed(detail: impl Into<String>) -> Self {
        Self {
            unauthenticated: false,
            detail: detail.into(),
        }
    }
    fn refused(detail: impl Into<String>) -> Self {
        Self {
            unauthenticated: true,
            detail: detail.into(),
        }
    }
}

struct Probe {
    account: String,
    workspace: Option<String>,
    scopes: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
struct Credential {
    token: String,
    fields: Map<String, Value>,
}

/// Stored as the bare token when there are no fields, else as JSON with token and fields.
fn encode_credential(c: &Credential) -> String {
    if c.fields.is_empty() {
        c.token.clone()
    } else {
        json!({ "token": c.token, "fields": c.fields }).to_string()
    }
}

fn decode_credential(text: &str) -> Credential {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let (Some(token), Some(fields)) = (
            v.get("token").and_then(Value::as_str),
            v.get("fields").and_then(Value::as_object),
        ) {
            return Credential {
                token: token.to_string(),
                fields: fields.clone(),
            };
        }
    }
    Credential {
        token: text.to_string(),
        fields: Map::new(),
    }
}

fn read_credential(t3_home: &Path, tracker: &str, account_id: Option<&str>) -> Option<Credential> {
    let path = secrets_dir(t3_home).join(format!("{}.bin", secret_name(tracker, account_id)));
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    Some(decode_credential(&text))
}

fn write_credential(
    t3_home: &Path,
    tracker: &str,
    account_id: Option<&str>,
    credential: Option<&Credential>,
) -> Result<(), String> {
    let dir = secrets_dir(t3_home);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.bin", secret_name(tracker, account_id)));
    match credential {
        None => {
            let _ = std::fs::remove_file(path);
            Ok(())
        }
        Some(c) => std::fs::write(path, encode_credential(c)).map_err(|e| e.to_string()),
    }
}

/// One HTTP answer: status and body. Status 0 means the host could not be reached.
fn http_status(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let mut args: Vec<String> = vec![
        "-sS".into(),
        "--max-time".into(),
        "30".into(),
        "-X".into(),
        method.into(),
        "-H".into(),
        "Accept: application/json".into(),
        "-w".into(),
        "\n%{http_code}".into(),
    ];
    for (k, v) in headers {
        args.push("-H".into());
        args.push(format!("{k}: {v}"));
    }
    if let Some(body) = body {
        args.push("-H".into());
        args.push("Content-Type: application/json".into());
        args.push("--data-binary".into());
        args.push(body.into());
    }
    args.push(url.into());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = crate::forge::run(None, "curl", &arg_refs).map_err(|_| "unreachable".to_string())?;
    let (payload, status) = out.rsplit_once('\n').unwrap_or(("", out.as_str()));
    let code: u16 = status.trim().parse().unwrap_or(0);
    Ok((code, payload.to_string()))
}

fn linear_descriptor() -> Value {
    json!({
        "tracker": "linear",
        "displayName": "Linear",
        "host": "linear.app",
        "scopeNoun": "team",
        "credential": {
            "label": "Personal API key",
            "helpUrl": "https://linear.app/settings/account/security",
        },
    })
}

fn jira_descriptor() -> Value {
    json!({
        "tracker": "jira",
        "displayName": "Jira",
        "host": "atlassian.net",
        "scopeNoun": "project",
        "credential": {
            "label": "API token",
            "helpUrl": "https://id.atlassian.com/manage-profile/security/api-tokens",
            "fields": [
                { "key": "site", "label": "Site", "placeholder": "yourteam.atlassian.net" },
                { "key": "email", "label": "Account email", "placeholder": "you@example.com" },
            ],
        },
    })
}

fn descriptor(tracker: &str) -> Value {
    if tracker == "jira" {
        jira_descriptor()
    } else {
        linear_descriptor()
    }
}

/// The credential fields a tracker asks for, as (key, label).
fn descriptor_fields(tracker: &str) -> Vec<(String, String)> {
    descriptor(tracker)
        .pointer("/credential/fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .filter_map(|f| {
                    Some((
                        f.get("key")?.as_str()?.to_string(),
                        f.get("label")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn probe_linear(token: &str) -> Result<Probe, ProbeError> {
    let body = json!({
        "query": "query T3Viewer { viewer { id name displayName email } organization { urlKey } teams(first: 250) { nodes { key name } } }",
        "variables": {},
    })
    .to_string();
    let (status, text) = http_status(
        "POST",
        "https://api.linear.app/graphql",
        // A personal API key goes in as-is; Bearer is for OAuth tokens.
        &[("Authorization", token)],
        Some(&body),
    )
    .map_err(|_| ProbeError::failed("Linear could not be reached."))?;
    let parsed: Option<Value> = serde_json::from_str(text.trim()).ok();
    let errors: Vec<Value> = parsed
        .as_ref()
        .and_then(|v| v.get("errors"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_code = |code: &str| {
        errors.iter().any(|e| {
            e.pointer("/extensions/code").and_then(Value::as_str) == Some(code)
                || e.get("code").and_then(Value::as_str) == Some(code)
        })
    };
    if status == 429 || has_code("RATELIMITED") {
        return Err(ProbeError::failed("Linear's rate limit was reached."));
    }
    if status == 401 || status == 403 || has_code("AUTHENTICATION_ERROR") {
        return Err(ProbeError::refused("Linear rejected the API key."));
    }
    if status == 0 {
        return Err(ProbeError::failed("Linear could not be reached."));
    }
    if !errors.is_empty() {
        let message = errors[0]
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("Linear refused the request.");
        return Err(ProbeError::failed(message));
    }
    if !(200..300).contains(&status) {
        return Err(ProbeError::failed(format!(
            "Linear returned HTTP {status} with an unexpected body."
        )));
    }
    let data = parsed
        .as_ref()
        .and_then(|v| v.get("data"))
        .filter(|d| d.get("viewer").is_some())
        .ok_or_else(|| ProbeError::failed("Linear returned an unexpected body."))?;
    let viewer = &data["viewer"];
    let account = ["displayName", "name", "email", "id"]
        .iter()
        .find_map(|k| viewer.get(*k).and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let workspace = data
        .pointer("/organization/urlKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let scopes = data
        .pointer("/teams/nodes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|t| json!({ "key": t.get("key"), "name": t.get("name") }))
                .collect()
        })
        .unwrap_or_default();
    Ok(Probe {
        account,
        workspace,
        scopes,
    })
}

/// A bare site name, a host, or any page of the site, as the https origin requests go to.
fn jira_site_origin(site: &str) -> Option<String> {
    let trimmed = site.trim();
    let bare_name = !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    let named = if bare_name {
        format!("{trimmed}.atlassian.net")
    } else {
        trimmed.to_string()
    };
    let has_scheme = match named.chars().next() {
        Some(c) if c.is_ascii_alphabetic() => named
            .find("://")
            .map(|i| {
                i > 0
                    && named[1..i]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            })
            .unwrap_or(false),
        _ => false,
    };
    let candidate = if has_scheme {
        named
    } else {
        format!("https://{named}")
    };
    let url = url::Url::parse(&candidate).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    if !host.contains('.') {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn jira_said(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let mut messages: Vec<String> = Vec::new();
    if let Some(list) = v.get("errorMessages").and_then(Value::as_array) {
        messages.extend(list.iter().filter_map(Value::as_str).map(str::to_string));
    }
    if let Some(map) = v.get("errors").and_then(Value::as_object) {
        messages.extend(map.values().filter_map(Value::as_str).map(str::to_string));
    }
    if let Some(m) = v.get("message").and_then(Value::as_str) {
        messages.push(m.to_string());
    }
    messages
        .into_iter()
        .find(|m| !m.trim().is_empty())
        .map(|m| m.trim().to_string())
}

fn jira_get(origin: &str, auth: &str, path: &str) -> Result<Value, ProbeError> {
    let url = format!("{origin}{path}");
    let (status, body) = http_status("GET", &url, &[("Authorization", auth)], None)
        .map_err(|_| ProbeError::failed("Jira could not be reached."))?;
    if status == 0 {
        return Err(ProbeError::failed("Jira could not be reached."));
    }
    if !(200..300).contains(&status) {
        let said = jira_said(&body);
        return Err(match status {
            429 => ProbeError::failed("Jira's rate limit was reached."),
            401 => ProbeError::refused("Jira rejected the email or API token."),
            404 => ProbeError::failed(
                said.unwrap_or_else(|| "Jira has nothing at that address.".into()),
            ),
            403 => ProbeError::failed(
                said.unwrap_or_else(|| "This Jira account is not allowed to do that.".into()),
            ),
            _ => {
                ProbeError::failed(said.unwrap_or_else(|| format!("Jira returned HTTP {status}.")))
            }
        });
    }
    serde_json::from_str(body.trim())
        .map_err(|_| ProbeError::failed("Jira returned an unexpected body."))
}

fn probe_jira(credential: &Credential) -> Result<Probe, ProbeError> {
    let field = |k: &str| {
        credential
            .fields
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let Some(origin) = jira_site_origin(field("site")) else {
        return Err(ProbeError::refused(
            "Enter the Jira site as yourteam.atlassian.net.",
        ));
    };
    let email = field("email").trim().to_string();
    if email.is_empty() {
        return Err(ProbeError::refused("Enter the Jira account's email."));
    }
    let auth = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{email}:{}", credential.token)
        )
    );
    let me = jira_get(&origin, &auth, "/rest/api/3/myself")?;
    if me.get("accountId").and_then(Value::as_str).is_none() {
        return Err(ProbeError::failed("Jira returned an unexpected body."));
    }
    let mut projects: Vec<Value> = Vec::new();
    for page in 0..5 {
        let path = format!(
            "/rest/api/3/project/search?startAt={}&maxResults=100&orderBy=name",
            page * 100
        );
        let answer = jira_get(&origin, &auth, &path)?;
        let Some(values) = answer.get("values").and_then(Value::as_array) else {
            return Err(ProbeError::failed("Jira returned an unexpected body."));
        };
        if values.iter().any(|p| {
            p.get("key").and_then(Value::as_str).is_none()
                || p.get("name").and_then(Value::as_str).is_none()
        }) {
            return Err(ProbeError::failed("Jira returned an unexpected body."));
        }
        let count = values.len();
        projects.extend(values.iter().cloned());
        if count < 100 {
            break;
        }
    }
    let text = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let account = text(&me, "displayName")
        .or_else(|| text(&me, "emailAddress"))
        .unwrap_or_else(|| me["accountId"].as_str().unwrap_or("").to_string());
    let workspace = url::Url::parse(&origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));
    let scopes = projects
        .iter()
        .filter(|p| text(p, "key").is_some() && text(p, "name").is_some())
        .map(|p| json!({ "key": p.get("key"), "name": p.get("name") }))
        .collect();
    Ok(Probe {
        account,
        workspace,
        scopes,
    })
}

fn probe(tracker: &str, credential: &Credential) -> Result<Probe, ProbeError> {
    if tracker == "jira" {
        probe_jira(credential)
    } else {
        probe_linear(&credential.token)
    }
}

fn account_fields(conn: &mut Value, account_id: Option<&str>) {
    if let Some(id) = account_id {
        conn["accountId"] = json!(id);
    }
}

fn disconnected(tracker: &str, account_id: Option<&str>) -> Value {
    let mut conn = descriptor(tracker);
    account_fields(&mut conn, account_id);
    conn["connected"] = json!(false);
    conn["account"] = Value::Null;
    conn["detail"] = Value::Null;
    conn["scopes"] = json!([]);
    conn
}

fn connected(
    tracker: &str,
    account_id: Option<&str>,
    credential: &Credential,
    probed: &Probe,
) -> Value {
    let mut conn = descriptor(tracker);
    account_fields(&mut conn, account_id);
    conn["connected"] = json!(true);
    conn["account"] = json!(probed.account);
    conn["detail"] = Value::Null;
    if let Some(workspace) = &probed.workspace {
        conn["workspace"] = json!(workspace);
    }
    conn["scopes"] = json!(probed.scopes);
    conn["fields"] = Value::Object(credential.fields.clone());
    conn
}

/// The tracker's view of a stored credential; a refusal is status, not a failure.
fn connection_for(state: &AppState, tracker: &str, account_id: Option<&str>) -> Value {
    let Some(credential) = read_credential(&state.t3_home, tracker, account_id) else {
        return disconnected(tracker, account_id);
    };
    match probe(tracker, &credential) {
        Ok(probed) => connected(tracker, account_id, &credential, &probed),
        Err(e) => {
            let mut conn = descriptor(tracker);
            account_fields(&mut conn, account_id);
            conn["connected"] = json!(true);
            conn["account"] = Value::Null;
            conn["detail"] = json!(if e.detail.trim().is_empty() {
                "The issue tracker request failed.".to_string()
            } else {
                e.detail
            });
            conn["scopes"] = json!([]);
            conn["fields"] = Value::Object(credential.fields.clone());
            conn
        }
    }
}

fn saved_accounts(state: &AppState) -> Vec<(String, String)> {
    state.db.list_issue_tracker_accounts()
}

fn require_account(
    state: &AppState,
    tracker: &str,
    account_id: Option<&str>,
) -> Result<(), ConnError> {
    let Some(id) = account_id else {
        return Ok(());
    };
    if saved_accounts(state)
        .iter()
        .any(|(t, a)| t == tracker && a == id)
    {
        return Ok(());
    }
    Err(ConnError::new(
        tracker,
        "failed",
        "This account is not saved on the server.",
    ))
}

fn trackers_list(state: &AppState) -> Result<Value, ConnError> {
    let trackers: Vec<Value> = ["linear", "jira"]
        .iter()
        .map(|t| connection_for(state, t, None))
        .collect();
    let accounts: Vec<Value> = saved_accounts(state)
        .iter()
        .filter(|(t, _)| t == "linear" || t == "jira")
        .map(|(t, a)| connection_for(state, t, Some(a)))
        .collect();
    let mut bindings = Map::new();
    let mut account_bindings = Map::new();
    for (project_id, binding) in state.db.issue_tracker_bindings() {
        if binding.get("accountId").is_some() {
            account_bindings.insert(project_id, binding);
        } else {
            bindings.insert(project_id, binding);
        }
    }
    Ok(json!({
        "trackers": trackers,
        "accounts": accounts,
        "bindings": bindings,
        "accountBindings": account_bindings,
    }))
}

/// Whether another of the tracker's accounts already holds this exact credential.
fn held_elsewhere(
    state: &AppState,
    tracker: &str,
    account_id: Option<&str>,
    credential: &Credential,
) -> bool {
    let wanted = encode_credential(credential);
    let mut others: Vec<Option<String>> = vec![None];
    others.extend(
        saved_accounts(state)
            .into_iter()
            .filter(|(t, _)| t == tracker)
            .map(|(_, a)| Some(a)),
    );
    others
        .into_iter()
        .filter(|o| o.as_deref() != account_id)
        .any(|other| {
            let path = secrets_dir(&state.t3_home)
                .join(format!("{}.bin", secret_name(tracker, other.as_deref())));
            std::fs::read(path)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .is_some_and(|stored| stored == wanted)
        })
}

fn disconnect(
    state: &AppState,
    tracker: &str,
    account_id: Option<&str>,
) -> Result<Value, ConnError> {
    write_credential(&state.t3_home, tracker, account_id, None)
        .map_err(|e| ConnError::new(tracker, "failed", e))?;
    // Bindings to an account nobody is signed into would only produce errors in every listing.
    state
        .db
        .remove_issue_tracker_account(tracker, account_id)
        .map_err(|e| ConnError::new(tracker, "failed", e))?;
    Ok(disconnected(tracker, account_id))
}

fn trackers_connect(state: &AppState, payload: &Value) -> Result<Value, ConnError> {
    let tracker = payload
        .get("tracker")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if tracker != "linear" && tracker != "jira" {
        return Err(ConnError::new(
            &tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        ));
    }
    let requested_account = payload.get("accountId").and_then(Value::as_str);
    let add_account = payload.get("addAccount").and_then(Value::as_bool) == Some(true);
    let token = payload.get("token").and_then(Value::as_str);
    if token.is_none() {
        if add_account {
            return Err(ConnError::new(
                &tracker,
                "failed",
                "A new account needs a credential.",
            ));
        }
        require_account(state, &tracker, requested_account)?;
        return disconnect(state, &tracker, requested_account);
    }
    let token = token.unwrap_or("");
    let input_fields = payload.get("fields").and_then(Value::as_object);
    let wanted = descriptor_fields(&tracker);
    if wanted
        .iter()
        .any(|(key, _)| input_fields.and_then(|f| f.get(key)).is_none())
    {
        let label = wanted
            .iter()
            .find(|(key, _)| input_fields.and_then(|f| f.get(key)).is_none())
            .map(|(_, label)| label.clone())
            .unwrap_or_default();
        let display = descriptor(&tracker)["displayName"]
            .as_str()
            .unwrap_or("")
            .to_string();
        return Err(ConnError::new(
            &tracker,
            "rejected",
            format!("{display} needs its {} too.", label.to_lowercase()),
        ));
    }
    let mut fields = Map::new();
    for (key, _) in &wanted {
        if let Some(v) = input_fields.and_then(|f| f.get(key)) {
            fields.insert(key.clone(), v.clone());
        }
    }
    let credential = Credential {
        token: token.to_string(),
        fields,
    };
    // The tracker is asked before anything is stored, so a refused credential is never saved.
    let probed = probe(&tracker, &credential).map_err(|e| {
        ConnError::new(
            &tracker,
            if e.unauthenticated {
                "rejected"
            } else {
                "failed"
            },
            e.detail,
        )
    })?;
    let new_id;
    let account_id: Option<&str> = if add_account {
        new_id = uuid::Uuid::new_v4().to_string();
        Some(new_id.as_str())
    } else {
        require_account(state, &tracker, requested_account)?;
        requested_account
    };
    if held_elsewhere(state, &tracker, account_id, &credential) {
        return Err(ConnError::new(
            &tracker,
            "failed",
            "This credential is already connected as another account.",
        ));
    }
    write_credential(&state.t3_home, &tracker, account_id, Some(&credential))
        .map_err(|e| ConnError::new(&tracker, "failed", e))?;
    if add_account {
        if let Some(id) = account_id {
            if let Err(e) = state.db.add_issue_tracker_account(&tracker, id, &now_iso()) {
                let _ = write_credential(&state.t3_home, &tracker, account_id, None);
                return Err(ConnError::new(&tracker, "failed", e));
            }
        }
    }
    Ok(connected(&tracker, account_id, &credential, &probed))
}

fn trackers_bind(state: &AppState, payload: &Value) -> Result<Value, ConnError> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if state.db.project(project_id).is_none() {
        return Err(ConnError::new(
            "linear",
            "failed",
            format!("project {project_id} not found"),
        ));
    }
    match payload.get("binding") {
        Some(Value::Null) | None => {
            // Older clients cannot see a project bound with an added account and offer it as
            // unbound; an unbind that does not name the binding's account leaves it alone.
            let current = state.db.issue_tracker_binding(project_id);
            let named = payload.get("accountId").and_then(Value::as_str);
            if let Some(current) = current {
                if current.get("accountId").and_then(Value::as_str) != named {
                    return Ok(Value::Null);
                }
            }
            state
                .db
                .unbind_issue_tracker(project_id)
                .map_err(|e| ConnError::new("linear", "failed", e))?;
        }
        Some(binding) => {
            let tracker = binding
                .get("tracker")
                .and_then(Value::as_str)
                .unwrap_or("linear")
                .to_string();
            let account = binding.get("accountId").and_then(Value::as_str);
            if tracker == "linear" || tracker == "jira" {
                require_account(state, &tracker, account)?;
            }
            state
                .db
                .bind_issue_tracker(project_id, binding)
                .map_err(|e| ConnError::new(&tracker, "failed", e))?;
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_name_matches_typescript_store() {
        assert_eq!(secret_name("linear", None), "issue-tracker-bGluZWFy-token");
    }

    #[test]
    fn github_issue_states_are_open_or_closed() {
        assert_eq!(issue_state(false, "Open")["category"], "open");
        assert_eq!(issue_state(true, "Closed")["category"], "closed");
    }

    #[test]
    fn jira_site_origin_matches_typescript() {
        assert_eq!(
            jira_site_origin("acme").as_deref(),
            Some("https://acme.atlassian.net")
        );
        assert_eq!(
            jira_site_origin(" https://other.atlassian.net/jira/software ").as_deref(),
            Some("https://other.atlassian.net")
        );
        assert_eq!(
            jira_site_origin("other.atlassian.net").as_deref(),
            Some("https://other.atlassian.net")
        );
        assert_eq!(jira_site_origin("http://plain.test"), None);
        // A bare name is a site name, so it gets the atlassian.net suffix.
        assert_eq!(
            jira_site_origin("localhost").as_deref(),
            Some("https://localhost.atlassian.net")
        );
        assert_eq!(jira_site_origin("http://localhost"), None);
        assert_eq!(jira_site_origin(""), None);
    }

    #[test]
    fn credentials_round_trip_like_the_typescript_store() {
        let bare = Credential {
            token: "lin_key".into(),
            fields: Map::new(),
        };
        assert_eq!(encode_credential(&bare), "lin_key");
        assert_eq!(decode_credential("lin_key"), bare);
        let mut fields = Map::new();
        fields.insert("site".into(), json!("acme.atlassian.net"));
        fields.insert("email".into(), json!("j@acme.test"));
        let jira = Credential {
            token: "tok".into(),
            fields,
        };
        assert_eq!(decode_credential(&encode_credential(&jira)), jira);
    }

    #[test]
    fn jira_error_bodies_report_their_first_message() {
        assert_eq!(
            jira_said(r#"{"errorMessages":["No project"],"errors":{}}"#).as_deref(),
            Some("No project")
        );
        assert_eq!(jira_said("not json"), None);
    }

    #[test]
    fn connection_errors_are_typed() {
        let e = ConnError::new("jira", "rejected", "  ");
        assert_eq!(e.to_json()["_tag"], "IssueTrackerConnectionError");
        assert_eq!(e.to_json()["detail"], "The issue tracker request failed.");
    }
}
