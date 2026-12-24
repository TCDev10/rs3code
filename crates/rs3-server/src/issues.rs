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
        "issueTrackers.list" => trackers_list(state),
        "issueTrackers.connect" => trackers_connect(state, payload),
        "issueTrackers.bindProject" => trackers_bind(state, payload),
        other => Err(format!("{other} is not an issue method")),
    }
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

fn write_secret(
    t3_home: &Path,
    tracker: &str,
    account_id: Option<&str>,
    token: Option<&str>,
    fields: &Value,
) -> Result<(), String> {
    let dir = secrets_dir(t3_home);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.bin", secret_name(tracker, account_id)));
    match token {
        None => {
            let _ = std::fs::remove_file(path);
            Ok(())
        }
        Some(token) => {
            let body = if fields.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                token.to_string()
            } else {
                json!({ "token": token, "fields": fields }).to_string()
            };
            std::fs::write(path, body).map_err(|e| e.to_string())
        }
    }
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

fn probe_linear(token: &str) -> Result<(String, Vec<Value>), String> {
    let data = linear_graphql(
        token,
        "query { viewer { displayName } teams(first: 50) { nodes { key name } } }",
        json!({}),
    )?;
    let account = data
        .pointer("/viewer/displayName")
        .and_then(Value::as_str)
        .unwrap_or("linear")
        .to_string();
    let scopes = data
        .pointer("/teams/nodes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|t| {
                    json!({
                        "key": t.get("key"),
                        "name": t.get("name"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((account, scopes))
}

fn connection_for(state: &AppState, tracker: &str, descriptor: Value) -> Value {
    let token = read_secret(&state.t3_home, tracker, None);
    let mut conn = descriptor;
    conn["connected"] = json!(token.is_some());
    conn["account"] = Value::Null;
    conn["detail"] = Value::Null;
    conn["scopes"] = json!([]);
    if let Some(token) = token {
        if tracker == "linear" {
            match probe_linear(&token) {
                Ok((account, scopes)) => {
                    conn["account"] = json!(account);
                    conn["scopes"] = json!(scopes);
                }
                Err(e) => conn["detail"] = json!(e),
            }
        }
    }
    conn
}

fn trackers_list(state: &AppState) -> Result<Value, String> {
    let mut bindings = Map::new();
    for (project_id, binding) in state.db.issue_tracker_bindings() {
        bindings.insert(project_id, binding);
    }
    Ok(json!({
        "trackers": [
            connection_for(state, "linear", linear_descriptor()),
            connection_for(state, "jira", jira_descriptor()),
        ],
        "bindings": bindings,
    }))
}

fn trackers_connect(state: &AppState, payload: &Value) -> Result<Value, String> {
    let tracker = str_field(payload, "tracker")?;
    if tracker != "linear" && tracker != "jira" {
        return Err("This server has no such issue tracker.".into());
    }
    let token = payload.get("token").and_then(Value::as_str);
    let fields = payload.get("fields").cloned().unwrap_or(json!({}));
    if token.is_none() || payload.get("token") == Some(&Value::Null) {
        write_secret(&state.t3_home, tracker, None, None, &fields)?;
        state.db.clear_issue_tracker_bindings(tracker)?;
        let descriptor = if tracker == "linear" {
            linear_descriptor()
        } else {
            jira_descriptor()
        };
        return Ok(connection_for(state, tracker, descriptor));
    }
    let token = token.unwrap();
    if tracker == "linear" {
        probe_linear(token).map_err(|e| format!("linear connection failed: {e}"))?;
    }
    write_secret(&state.t3_home, tracker, None, Some(token), &fields)?;
    let descriptor = if tracker == "linear" {
        linear_descriptor()
    } else {
        jira_descriptor()
    };
    Ok(connection_for(state, tracker, descriptor))
}

fn trackers_bind(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = str_field(payload, "projectId")?;
    if state.db.project(project_id).is_none() {
        return Err(format!("project {project_id} not found"));
    }
    match payload.get("binding") {
        Some(Value::Null) | None => state.db.unbind_issue_tracker(project_id)?,
        Some(binding) => state.db.bind_issue_tracker(project_id, binding)?,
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
}
