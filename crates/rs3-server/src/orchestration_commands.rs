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

/// The authority a pull request URL carries for its key, as the TypeScript
/// normalizeThreadPullRequestKey reads it: a Forgejo or Gitea link keeps its
/// host with any port, and an Azure DevOps link keeps a non-default port.
fn pr_url_authority(value: &Value) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value["url"].as_str()?).ok()?;
    if url.scheme() != "https" && url.scheme() != "http" {
        return None;
    }
    let hostname = url.host_str()?.to_lowercase();
    let path = url.path();
    let gitcafe = hostname == "git.cafe" || hostname == "staging.git.cafe";
    if gitcafe {
        return None;
    }
    let azure_path =
        regex::Regex::new(r"/((?:[^/]+/)*_git/[^/]+)/pullrequest/(\d+)(?:/|$)").unwrap();
    if let Some(captures) = azure_path.captures(path) {
        url.port()?;
        let repository = captures[1].trim_matches('/').to_owned();
        let number = captures[2].parse().ok()?;
        return Some((pr_url_host(&url), repository, number));
    }
    let forgejo_path = regex::Regex::new(r"^/([^/]+(?:/[^/]+)+)/pulls/(\d+)(?:/|$)").unwrap();
    let captures = forgejo_path.captures(path)?;
    let number = captures[2].parse().ok()?;
    Some((pr_url_host(&url), captures[1].to_owned(), number))
}

fn pr_url_host(url: &url::Url) -> String {
    let hostname = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{hostname}:{port}"),
        None => hostname,
    }
}

fn pr_key(value: &Value) -> (String, String, Option<u64>) {
    let repository = value["repository"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .trim_matches('/')
        .to_ascii_lowercase();
    let authority =
        pr_url_authority(value).and_then(|(authority, parsed_repository, parsed_number)| {
            let same_repository =
                crate::orchestration_shell::canonical_repository_path(&parsed_repository)
                    == crate::orchestration_shell::canonical_repository_path(&repository);
            (same_repository && value["number"].as_u64() == Some(parsed_number))
                .then_some(authority)
        });
    let host = authority
        .or_else(|| {
            value["host"]
                .as_str()
                .filter(|host| !host.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            let uri = value["url"].as_str()?.parse::<axum::http::Uri>().ok()?;
            Some(uri.host()?.to_owned())
        })
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let organization = host
        .strip_suffix(".visualstudio.com")
        .filter(|prefix| !prefix.contains('.'));
    let parts: Vec<_> = repository.split('/').collect();
    let azure = match (host.as_str(), parts.as_slice()) {
        ("dev.azure.com", [org, "_git", repo] | [org, "defaultcollection", "_git", repo]) => {
            Some(format!("{org}/{repo}/_git/{repo}"))
        }
        ("ssh.dev.azure.com" | "vs-ssh.visualstudio.com", ["v3", org, project, repo])
        | ("dev.azure.com", [org, project, "_git", repo]) => {
            Some(format!("{org}/{project}/_git/{repo}"))
        }
        (_, parts) if organization.is_some() => {
            let org = organization.unwrap();
            match parts.strip_prefix(&["defaultcollection"]).unwrap_or(parts) {
                [project, "_git", repo] => Some(format!("{org}/{project}/_git/{repo}")),
                ["_git", repo] => Some(format!("{org}/{repo}/_git/{repo}")),
                _ => None,
            }
        }
        _ => None,
    };
    let number = value["number"].as_u64();
    if let Some(repo) = azure {
        return ("dev.azure.com".into(), repo, number);
    }
    let repo = repository.trim_end_matches(".git");
    let (host, repo) = match host.as_str() {
        "source.tanstack.com" => (
            host.as_str(),
            repo.strip_prefix('@')
                .or_else(|| repo.strip_prefix("%40"))
                .unwrap_or(repo)
                .trim_end_matches(".private"),
        ),
        "altssh.gitlab.com" => ("gitlab.com", repo),
        "ssh.bitbucket.org" | "altssh.bitbucket.org" if parts.len() == 2 => ("bitbucket.org", repo),
        _ => (host.as_str(), repo),
    };
    (host.to_owned(), repo.to_owned(), number)
}

fn path_claim(path: &str, pattern: &str) -> Option<(String, u64)> {
    let captures = regex::Regex::new(pattern).unwrap().captures(path)?;
    let number = captures[2].parse::<u64>().ok()?;
    (number > 0 && number <= 9_007_199_254_740_991).then(|| {
        (
            crate::orchestration_shell::canonical_repository_path(&captures[1]),
            number,
        )
    })
}

/// A change request URL as the TypeScript source control registry parses it, with the
/// definition that claimed it.
fn parse_change_request_url(
    url: &url::Url,
) -> Option<(&'static str, String, String, u64, Option<String>)> {
    if url.scheme() != "https" && url.scheme() != "http" {
        return None;
    }
    let hostname = url.host_str()?.to_lowercase();
    let path = url.path();
    let authority = pr_url_host(url);
    if hostname == "git.cafe" || hostname == "staging.git.cafe" {
        if let Some((repository, number)) = path_claim(path, r"^/([^/]+/[^/]+)/pulls?/(\d+)(?:/|$)")
        {
            return Some(("gitcafe", hostname, repository, number, None));
        }
    } else {
        if hostname == "source.tanstack.com" {
            if let Some((repository, number)) =
                path_claim(path, r"^/(?:@|%40)?([^/@%]+/[^/]+)/pull/(\d+)(?:/|$)")
            {
                let repository = repository
                    .strip_suffix(".private")
                    .unwrap_or(&repository)
                    .to_owned();
                return Some(("tanstack", hostname, repository, number, None));
            }
        }
        if hostname == "cursor.com" || hostname == "www.cursor.com" {
            if let Some((repository, number)) =
                path_claim(path, r"^/codebase/([^/]+/[^/]+)/pull/(\d+)(?:/|$)")
            {
                return Some((
                    "origin",
                    "origin.cursor.com".into(),
                    repository,
                    number,
                    None,
                ));
            }
        }
        if let Some((repository, number)) =
            path_claim(path, r"^/((?:[^/]+/)*_git/[^/]+)/pullrequest/(\d+)(?:/|$)")
        {
            let port = url.port().map(|_| authority.clone());
            return Some(("azure", hostname, repository, number, port));
        }
        if let Some((repository, number)) =
            path_claim(path, r"^/([^/]+(?:/[^/]+)+)/-/merge_requests/(\d+)(?:/|$)")
        {
            return Some(("gitlab", hostname, repository, number, None));
        }
        if let Some((repository, number)) = path_claim(path, r"^/([^/]+/[^/]+)/pull/(\d+)(?:/|$)") {
            return Some(("github", hostname, repository, number, None));
        }
        if let Some((repository, number)) =
            path_claim(path, r"^/([^/]+(?:/[^/]+)+)/pulls/(\d+)(?:/|$)")
        {
            return Some(("forgejo", hostname, repository, number, Some(authority)));
        }
        let bitbucket = hostname == "bitbucket.org"
            || hostname.ends_with(".bitbucket.org")
            || hostname.split('.').any(|label| label == "bitbucket");
        if bitbucket {
            if let Some((repository, number)) =
                path_claim(path, r"^/([^/]+/[^/]+)/pull-requests/(\d+)(?:/|$)")
            {
                return Some(("bitbucket", hostname, repository, number, None));
            }
        }
    }
    None
}

fn canonical_forge_key(host: &str, repository: &str) -> (String, String) {
    let key = pr_key(&json!({"host": host, "repository": repository, "number": 1}));
    (key.0, key.1)
}

/// The key of a legacy linked or branch pull request, as the TypeScript
/// legacyThreadPullRequestKey reads it: from the URL when a forge claims it and the
/// URL's number matches, for Forgejo, Azure DevOps and TanStack Source links.
fn legacy_pr_key(linked: &Value) -> (String, String, Option<u64>) {
    let number = linked["number"].as_u64();
    let url = linked["url"].as_str().unwrap_or_default();
    if let Ok(parsed_url) = url::Url::parse(url) {
        if let Some((kind, host, repository, parsed_number, authority)) =
            parse_change_request_url(&parsed_url)
        {
            let azure_known =
                kind == "azure" && canonical_forge_key(&host, &repository).0 == "dev.azure.com";
            if number == Some(parsed_number)
                && (authority.is_some() || kind == "tanstack" || azure_known)
            {
                let (host, repository) =
                    canonical_forge_key(authority.as_deref().unwrap_or(&host), &repository);
                return (host, repository, Some(parsed_number));
            }
        }
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".into());
    (
        host,
        linked["repository"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        number,
    )
}

fn canonical_pr_url(value: &str) -> String {
    if let Ok(uri) = value.parse::<axum::http::Uri>() {
        if let Some(host @ ("git.cafe" | "staging.git.cafe")) = uri.host() {
            let mut path = uri.path().trim_start_matches('/').split('/');
            if let (Some(owner), Some(repo), Some("pull" | "pulls"), Some(number)) =
                (path.next(), path.next(), path.next(), path.next())
            {
                if let Ok(number) = number.parse::<u64>() {
                    if number > 0 && !owner.is_empty() && !repo.is_empty() {
                        return format!("https://{host}/{owner}/{repo}/pulls/{number}");
                    }
                }
            }
        }
    }
    value.to_owned()
}

fn pr_link(key: &(String, String, Option<u64>), url: &str, source: &str, now: &Value) -> Value {
    json!({"host":key.0,"repository":key.1,"number":key.2,"source":source,
        "url":canonical_pr_url(url),"linkedAt":now,"stack":null,"snapshot":null})
}

fn update_pr(thread: &mut Value, cmd: &Value, now: &Value) -> Result<(), String> {
    let kind = required(cmd, "type")?;
    // A thread from before pull request lists shows its legacy linked pull request.
    let mut links = match thread["pullRequests"].as_array() {
        Some(links) => links.clone(),
        None if thread["linkedPullRequest"].is_object() => {
            let linked = &thread["linkedPullRequest"];
            let mut link = pr_link(
                &legacy_pr_key(linked),
                linked["url"].as_str().unwrap_or_default(),
                "manual",
                &json!("1970-01-01T00:00:00.000Z"),
            );
            vec![{
                link["linkedAt"] = json!("1970-01-01T00:00:00.000Z");
                link
            }]
        }
        None => Vec::new(),
    };
    if kind == "thread.pull-request.sync" {
        copy_field(thread, cmd, "branchPullRequest");
        if let Some(replacement) = cmd.get("linkedPullRequest") {
            let url = required(replacement, "url")?;
            let old = legacy_pr_key(&thread["linkedPullRequest"]);
            let new = legacy_pr_key(replacement);
            let mut link = pr_link(&new, url, "manual", now);
            if let Some(existing) = links.iter().find(|link| pr_key(link) == new) {
                for key in ["watch", "endedWatch", "repositoryWebUrl"] {
                    copy_field(&mut link, existing, key);
                }
            }
            links.retain(|link| {
                let key = pr_key(link);
                key != old && key != new
            });
            links.push(link);
            thread["pullRequests"] = json!(links);
            thread["linkedPullRequest"] = replacement.clone();
        }
        return Ok(());
    }
    // A sync's url is the host's address for the link it names, not part of that key.
    let key = if kind == "thread.pull-request-link.sync" {
        let mut named = cmd.clone();
        named.as_object_mut().map(|object| object.remove("url"));
        pr_key(&named)
    } else {
        pr_key(cmd)
    };
    if key.0.is_empty() || key.1.is_empty() || key.2.is_none_or(|number| number == 0) {
        return Err("Invalid pull request key".into());
    }
    let position = links.iter().position(|link| pr_key(link) == key);
    if let Some(position) = position {
        if matches!(
            kind,
            "thread.pull-request.unlink"
                | "thread.pull-request-link.sync"
                | "thread.pull-request.watch"
        ) {
            let mut kept = links
                .iter()
                .find(|link| pr_key(link) == key && link["source"] != "stack-dismissed")
                .unwrap_or(&links[position])
                .clone();
            if kept["watch"].is_null() {
                if let Some(other) = links
                    .iter()
                    .find(|link| pr_key(link) == key && link["watch"].is_object())
                {
                    copy_field(&mut kept, other, "watch");
                }
            }
            links[position] = kept;
            let mut index = 0;
            links.retain(|link| {
                let keep = index == position || pr_key(link) != key;
                index += 1;
                keep
            });
        }
    }
    let new_link = |input: &Value| -> Result<Value, String> {
        let mut link = pr_link(
            &key,
            required(input, "url")?,
            required(input, "source")?,
            now,
        );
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
                let mut link = links[position].clone();
                copy_field(&mut link, cmd, "source");
                link["url"] = json!(canonical_pr_url(required(cmd, "url")?));
                copy_field(&mut link, cmd, "repositoryWebUrl");
                links.retain(|entry| pr_key(entry) != key);
                links.push(link);
            } else {
                let link = new_link(cmd)?;
                if links
                    .iter()
                    .any(|old| old["source"] != "stack-dismissed" && old["url"] == link["url"])
                {
                    return Ok(());
                }
                let branch = &thread["branchPullRequest"];
                let branch_key = legacy_pr_key(branch);
                if (cmd["source"] == "manual"
                    || (cmd["source"] == "created"
                        && (branch_key.0 != key.0 || branch_key.1 != key.1)))
                    && links.iter().all(|link| link["source"] == "stack-dismissed")
                    && branch_key != key
                    && !links.iter().any(|link| pr_key(link) == branch_key)
                {
                    if let Some(url) = branch["url"].as_str() {
                        links.insert(0, pr_link(&branch_key, url, "manual", now));
                    }
                }
                links.push(link);
            }
        }
        "thread.pull-request.unlink" => {
            let Some(position) = position else {
                return Ok(());
            };
            let mut link = links.remove(position);
            if legacy_pr_key(&thread["branchPullRequest"]) == key
                || link["source"] == "stack"
                || link["source"] == "stack-dismissed"
                || !link["stack"].is_null()
                || links
                    .iter()
                    .any(|other| other["source"] == "stack-dismissed" && pr_key(other) == key)
                || links.iter().any(|other| {
                    let other_key = pr_key(other);
                    other_key.0 == key.0
                        && other_key.1 == key.1
                        && crate::orchestration::list(&other["stack"], "layers")
                            .iter()
                            .any(|layer| layer["number"].as_u64() == key.2)
                })
            {
                link["source"] = json!("stack-dismissed");
                if let Some(link) = link.as_object_mut() {
                    link.remove("watch");
                }
                links.insert(position, link);
            }
        }
        "thread.pull-request-link.sync" => {
            let Some(position) = position else {
                return Ok(());
            };
            links[position]["host"] = json!(key.0);
            links[position]["repository"] = json!(key.1);
            if let Some(url) = cmd["url"].as_str() {
                links[position]["url"] = json!(canonical_pr_url(url));
            }
            for field in ["snapshot", "stack"] {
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
                    link["watch"] = if let Some(ended) = link["endedWatch"].as_object() {
                        let mut next = json!({
                            "startedAt": now,
                            "headSha": ended.get("headSha").cloned().unwrap_or(Value::Null),
                            "failedChecks": ended.get("failedChecks").cloned().unwrap_or_else(|| json!([])),
                            "passed": ended.get("passed").cloned().unwrap_or_else(|| json!(false)),
                            "passedChecks": ended.get("passedChecks").cloned().unwrap_or_else(|| json!([])),
                            "conflicting": ended.get("conflicting").cloned().unwrap_or_else(|| json!(false)),
                            "awaitingBaseline": ended.get("awaitingBaseline").cloned().unwrap_or_else(|| json!("all")),
                            "remarksThrough": now,
                            "remarkIds": [],
                            "wakes": 0,
                        });
                        for field in [
                            "rebaseRequired",
                            "owedChecks",
                            "awaitingApproval",
                            "approvalAnnounced",
                            "checksAwaitedSince",
                        ] {
                            if let Some(value) = ended.get(field) {
                                next[field] = value.clone();
                            }
                        }
                        let checks_pending = match cmd.get("checksPending").and_then(Value::as_bool)
                        {
                            Some(value) => value,
                            None => {
                                link["snapshot"]["checksState"] == "pending"
                                    || ended.get("checksPending").and_then(Value::as_bool)
                                        == Some(true)
                            }
                        };
                        if checks_pending {
                            next["checksPending"] = json!(true);
                        }
                        next
                    } else {
                        let mut next = json!({
                            "startedAt":now, "headSha":null, "failedChecks":[], "passedChecks":[],
                            "passed":false, "remarksThrough":now, "remarkIds":[], "conflicting":false,
                            "wakes":0, "awaitingBaseline":"all",
                        });
                        let checks_pending = match cmd.get("checksPending").and_then(Value::as_bool)
                        {
                            Some(value) => value,
                            None => link["snapshot"]["checksState"] == "pending",
                        };
                        if checks_pending {
                            next["checksPending"] = json!(true);
                        }
                        next
                    };
                }
                if cmd["until"] == "merged" {
                    link["watch"]["until"] = json!("merged");
                }
                if cmd["until"] == "checks" {
                    link["watch"].as_object_mut().unwrap().remove("until");
                }
            } else if let Some(watch) = link
                .as_object_mut()
                .and_then(|object| object.remove("watch"))
            {
                link["endedWatch"] = watch;
            }
        }
        _ => return Err("Invalid pull request command".into()),
    }
    if matches!(
        kind,
        "thread.pull-request.link" | "thread.pull-request.unlink" | "thread.pull-request-link.sync"
    ) {
        let linked = &thread["linkedPullRequest"];
        if linked.is_object()
            && !links.iter().any(|other| {
                other["source"] != "stack-dismissed" && pr_key(other) == legacy_pr_key(linked)
            })
        {
            thread["linkedPullRequest"] = Value::Null;
        }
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
    if let Some(mode_val) = cmd.get("mode") {
        match mode_val.as_str() {
            Some("chat" | "code") => {
                thread["mode"] = mode_val.clone();
            }
            _ => return Err("Thread mode must be 'chat' or 'code'".into()),
        }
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

pub(crate) fn epoch(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|date| date.timestamp_millis())
}

pub(crate) fn pending_guest(thread: &Value) -> bool {
    thread["pendingGuestMessageCount"]
        .as_u64()
        .unwrap_or_default()
        > 0
        || crate::orchestration::list(&thread["guestShare"], "messages")
            .iter()
            .any(|message| message["status"] == "pending")
}

fn group_wake_time(
    conn: &Connection,
    thread: &Value,
    group: &Value,
    now: &str,
) -> Result<Option<Value>, String> {
    let Some(now) = epoch(&json!(now)) else {
        return Ok(None);
    };
    if group["id"].is_null()
        || thread["group"]["id"] == group["id"]
        || !thread["archivedAt"].is_null()
        || !thread["pinnedAt"].is_null()
        || thread["settledOverride"] == "settled"
        || !thread["settledAt"].is_null()
        || epoch(&thread["snoozedUntil"]).is_some_and(|until| until > now)
        || pending_guest(thread)
    {
        return Ok(None);
    }
    let id = required(thread, "id")?;
    let needs_attention: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id=?1 AND status='pending')
         OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='queued')
         OR COALESCE((SELECT status='failed' FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1),0)",
        [id],|row| row.get(0),
    ).map_err(sql)?;
    if needs_attention {
        return Ok(None);
    }
    let mut statement = conn.prepare(
        "SELECT t.payload_json,
            (SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id ORDER BY ordinal DESC LIMIT 1),
            (SELECT completed_at FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id ORDER BY ordinal DESC LIMIT 1),
            EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests r
                WHERE r.thread_id=t.thread_id AND r.status='pending' AND
                 (r.kind!='user_input' OR COALESCE(julianday(json_extract(r.payload_json,'$.createdAt')) >
                    julianday(json_extract(t.payload_json,'$.snoozedAt')),1)))
         FROM orchestration_v2_projection_threads t
         WHERE t.thread_id!=?1 AND t.deleted_at IS NULL AND t.archived_at IS NULL
           AND json_extract(t.payload_json,'$.group.id')=?2
           AND json_extract(t.payload_json,'$.settledOverride') IS NOT 'settled'
           AND json_extract(t.payload_json,'$.settledAt') IS NULL",
    ).map_err(sql)?;
    let rows = statement
        .query_map(params![id, group["id"].as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .map_err(sql)?;
    let mut latest = None;
    for row in rows {
        let (raw, status, ended, request) = row.map_err(sql)?;
        let member: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let Some(until) = epoch(&member["snoozedUntil"]).filter(|until| *until > now) else {
            return Ok(None);
        };
        let snoozed_at = epoch(&member["snoozedAt"]);
        if request
            || pending_guest(&member)
            || (status.as_deref() == Some("failed")
                && (snoozed_at.is_none() || epoch(&json!(ended)) > snoozed_at))
            || crate::orchestration::list(&member, "pendingBackgroundTasks")
                .iter()
                .any(|task| {
                    task["needsUserAction"] == true
                        && (snoozed_at.is_none()
                            || task["needsUserActionAt"].is_null()
                            || epoch(&task["needsUserActionAt"]) > snoozed_at)
                })
        {
            return Ok(None);
        }
        latest = Some(latest.map_or(until, |value: i64| value.max(until)));
    }
    Ok(latest.map(|time| json!(crate::auth::iso(time))))
}

fn switches_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    let empty = serde_json::Map::new();
    let left = left.and_then(Value::as_object).unwrap_or(&empty);
    let right = right.and_then(Value::as_object).unwrap_or(&empty);
    left.len() == right.len() && left.iter().all(|(k, v)| right.get(k) == Some(v))
}

fn tool_overrides_equal(left: &Value, right: &Value) -> bool {
    switches_equal(left.get("mcpServers"), right.get("mcpServers"))
        && switches_equal(left.get("skills"), right.get("skills"))
}

fn load_settings_for_conn(conn: &Connection) -> Value {
    let Some(db_path) = conn.path() else {
        return Value::Null;
    };
    if db_path.is_empty() {
        return Value::Null;
    }
    let Some(dir) = std::path::Path::new(db_path).parent() else {
        return Value::Null;
    };
    std::fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null)
}

fn resolve_switch_drivers_and_keys(
    tx: &rusqlite::Connection,
    settings: &Value,
    current_instance: &str,
    target_instance: &str,
) -> Result<
    (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    String,
> {
    let current_driver =
        crate::orchestration_runtime::instance_driver_from_settings(settings, current_instance).or(
            crate::orchestration_runtime::instance_driver(tx, current_instance)?,
        );
    let target_driver =
        crate::orchestration_runtime::instance_driver_from_settings(settings, target_instance).or(
            crate::orchestration_runtime::instance_driver(tx, target_instance)?,
        );
    let current_continuation_key = current_driver.as_deref().map(|driver| {
        crate::orchestration_runtime::provider_continuation_key(settings, current_instance, driver)
    });
    let target_continuation_key = target_driver.as_deref().map(|driver| {
        crate::orchestration_runtime::provider_continuation_key(settings, target_instance, driver)
    });
    Ok((
        current_driver,
        target_driver,
        current_continuation_key,
        target_continuation_key,
    ))
}

impl Database {
    pub fn thread_command(&self, cmd: &Value, now: &str) -> Result<i64, String> {
        self.thread_command_inner(cmd, None, now)
    }

    #[cfg(test)]
    pub(crate) fn thread_command_with_settings(
        &self,
        cmd: &Value,
        settings: &Value,
        now: &str,
    ) -> Result<i64, String> {
        self.thread_command_inner(cmd, Some(settings), now)
    }

    fn thread_command_inner(
        &self,
        cmd: &Value,
        settings_override: Option<&Value>,
        now: &str,
    ) -> Result<i64, String> {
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
        if kind == "thread.pull-request.sync" {
            let root: Option<String> = tx.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
                [required(cmd,"projectId")?],|row| row.get(0),
            ).optional().map_err(sql)?;
            let sequence: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sequence),0) FROM orchestration_v2_events WHERE thread_id=?1",
                [id],|row|row.get(0),
            ).map_err(sql)?;
            if root.as_deref() != cmd["expected"]["workspaceRoot"].as_str()
                || root.is_none()
                || !thread["archivedAt"].is_null()
                || thread["projectId"] != cmd["projectId"]
                || [
                    "branch",
                    "worktreePath",
                    "linkedPullRequest",
                    "branchPullRequest",
                ]
                .iter()
                .any(|key| cmd["expected"][*key] != thread[*key])
                || (cmd.get("linkedPullRequest").is_some()
                    && cmd["snapshotSequence"]
                        .as_i64()
                        .is_none_or(|seen| seen < sequence))
            {
                return Err("Thread changed before pull request discovery".into());
            }
        }
        let mut loaded_settings: Option<Value> = None;
        if kind == "thread.tool-overrides.set"
            && !tool_overrides_equal(&cmd["toolOverrides"], &thread["toolOverrides"])
        {
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                    AND status IN ('preparing','starting','running','waiting'))
                 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id=?1 AND status='pending')",
                [id],|row| row.get(0),
            ).map_err(sql)?;
            if busy {
                return Err("Selection can change once the thread's current work finishes".into());
            }
        } else if matches!(kind, "thread.model-selection.set" | "provider.switch") {
            let target_instance = required(&cmd["modelSelection"], "instanceId")?;
            let current_instance = original["providerInstanceId"].as_str().unwrap_or_default();
            let instance_changed = original["modelSelection"]["instanceId"]
                .as_str()
                .unwrap_or(current_instance)
                != target_instance;
            let requires_detach = if instance_changed {
                true
            } else {
                let settings = match settings_override {
                    Some(settings) => settings,
                    None => loaded_settings.get_or_insert_with(|| load_settings_for_conn(&tx)),
                };
                let (
                    current_driver,
                    target_driver,
                    current_continuation_key,
                    target_continuation_key,
                ) = resolve_switch_drivers_and_keys(
                    &tx,
                    settings,
                    current_instance,
                    target_instance,
                )?;
                let selection_transition = if current_instance == target_instance
                    && original["modelSelection"] != cmd["modelSelection"]
                {
                    let caps = crate::orchestration_runtime::current_session_capabilities(
                        &tx,
                        id,
                        current_instance,
                    )?;
                    Some(crate::orchestration_runtime::plan_selection_transition(
                        target_driver.as_deref(),
                        &original["modelSelection"],
                        &cmd["modelSelection"],
                        caps.as_ref(),
                    )?)
                } else if current_instance == target_instance {
                    Some(crate::orchestration_runtime::SelectionTransition::ApplyOnNextTurn)
                } else {
                    None
                };
                let (_, release_ids) = crate::orchestration_runtime::plan_replaced_sessions(
                    &tx,
                    &crate::orchestration_runtime::SessionSwitch {
                        thread: id,
                        current_instance,
                        target_instance,
                        active_provider_thread_id: original["activeProviderThreadId"].as_str(),
                        current_model_selection: &original["modelSelection"],
                        target_model_selection: &cmd["modelSelection"],
                        current_runtime_mode: original["runtimeMode"].as_str().unwrap_or_default(),
                        target_runtime_mode: original["runtimeMode"].as_str().unwrap_or_default(),
                        current_workspace: original["worktreePath"].as_str().unwrap_or_default(),
                        target_workspace: original["worktreePath"].as_str().unwrap_or_default(),
                        current_driver: current_driver.as_deref(),
                        target_driver: target_driver.as_deref(),
                        current_continuation_key: current_continuation_key.as_deref(),
                        target_continuation_key: target_continuation_key.as_deref(),
                        selection_transition,
                        reason: "Provider or model selection changed.",
                        command,
                        time: now,
                    },
                )?;
                !release_ids.is_empty()
            };
            if requires_detach {
                let busy: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                            AND status IN ('preparing','starting','running','waiting'))",
                        [id],
                        |row| row.get(0),
                    )
                    .map_err(sql)?;
                if busy {
                    return Err(
                        "Selection can change once the thread's current work finishes".into(),
                    );
                }
            }
        }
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
        if kind == "thread.metadata.update" && cmd["limitRecovery"].is_object() {
            let recovery = &cmd["limitRecovery"];
            let reset_str = recovery["resetAt"].as_str().unwrap_or_default();
            let reset_ms = chrono::DateTime::parse_from_rfc3339(reset_str)
                .ok()
                .map(|dt| dt.timestamp_millis());
            let now_ms = chrono::DateTime::parse_from_rfc3339(now)
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0);
            if recovery["snooze"] == true && reset_ms.is_some_and(|ms| ms <= now_ms) {
                return Err("The reset time has passed. Retry the thread manually.".into());
            }
            if thread["settledOverride"] == "settled" {
                return Err("The thread is settled. Un-settle it to resume at the reset.".into());
            }
            let pending_req: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                      WHERE thread_id=?1 AND status='pending')",
                    [id],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            let latest_run: Option<(String, String, Option<String>, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT run_id, status, completed_at, json_extract(payload_json,'$.requestedAt'),
                      json_extract(payload_json,'$.rootNodeId')
                      FROM orchestration_v2_projection_runs
                      WHERE thread_id=?1 AND json_extract(payload_json,'$.startedAt') IS NOT NULL
                      ORDER BY ordinal DESC LIMIT 1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .optional()
                .map_err(sql)?;
            let run_ok = latest_run
                .as_ref()
                .is_some_and(|(run_id, status, _, _, _)| {
                    status == "failed" && recovery["runId"].as_str() == Some(run_id.as_str())
                });
            let run_anchor_ms = latest_run
                .as_ref()
                .and_then(|(_, _, completed, requested, _)| {
                    completed.as_deref().or(requested.as_deref())
                })
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|dt| dt.timestamp_millis());
            let failure_item: Option<String> = if let Some((run_id, _, _, _, Some(root_node))) =
                &latest_run
            {
                tx.query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items
                      WHERE thread_id=?1 AND run_id=?2 AND node_id=?3 AND type='error' AND status='failed'
                      ORDER BY updated_at DESC, ordinal DESC, turn_item_id DESC LIMIT 1",
                    params![id, run_id, root_node],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql)?
            } else {
                None
            };
            let failure_ok = failure_item
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .is_some_and(|item| {
                    item["failure"]["class"] == "usage_limit"
                        && item["failure"]["resetAt"].as_str() == Some(reset_str)
                });
            if reset_ms.is_none()
                || !thread["archivedAt"].is_null()
                || !run_ok
                || !failure_ok
                || reset_ms
                    .zip(run_anchor_ms)
                    .is_some_and(|(reset, anchor)| reset <= anchor)
                || pending_req
            {
                return Err(
                    "The provider limit changed before recovery could be configured.".into(),
                );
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
            if !thread["archivedAt"].is_null() {
                return Err("Thread is archived".into());
            }
            let blocked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id=?1 AND status='pending' AND kind!='user_input')
                 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_messages m ON m.message_id=json_extract(r.payload_json,'$.userMessageId')
                     WHERE r.thread_id=?1 AND r.status='queued' AND json_extract(m.payload_json,'$.notification') IS NULL
                     AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
                     AND json_extract(m.payload_json,'$.scheduledTaskId') IS NULL
                     AND NOT (
                        COALESCE(julianday(json_extract(?2,'$.resetAt')) > julianday(?3),0)
                        AND EXISTS(SELECT 1 FROM (
                            SELECT run_id,status,provider_instance_id FROM orchestration_v2_projection_runs
                            WHERE thread_id=?1 AND json_extract(payload_json,'$.startedAt') IS NOT NULL
                            ORDER BY ordinal DESC LIMIT 1
                        ) latest WHERE latest.status='failed'
                           AND latest.run_id=json_extract(?2,'$.runId')
                           AND latest.provider_instance_id=r.provider_instance_id)
                     ))",
                params![id,thread["limitRecovery"].to_string(),now],|row| row.get(0),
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
        if kind == "thread.auto-settle" {
            let recent_queued_wake: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='queued')
                 AND COALESCE((SELECT ABS((julianday(?2)-julianday(completed_at))*86400)<120
                     FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND json_extract(payload_json,'$.startedAt') IS NOT NULL
                     ORDER BY ordinal DESC LIMIT 1),0)",
                params![id,now], |row| row.get(0),
            ).map_err(sql)?;
            if recent_queued_wake {
                return Err("Thread has a queued run that may still start".into());
            }
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                    AND status IN ('preparing','starting','running','waiting'))
                 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id=?1 AND status='pending')",
                [id],|row| row.get(0),
            ).map_err(sql)?;
            if busy
                || !thread["pinnedAt"].is_null()
                || !thread["archivedAt"].is_null()
                || !thread["autoSettleDisabledAt"].is_null()
                || pending_guest(&thread)
            {
                return Err("Thread is no longer eligible for automatic settlement".into());
            }
        }
        let group_wake = if kind == "thread.group.set" {
            group_wake_time(&tx, &original, &cmd["group"], now)?
        } else {
            None
        };
        let event = if ignored {
            "thread.deleted"
        } else {
            apply_metadata(&mut thread, cmd, now, unread_at)?
        };
        if let Some(until) = group_wake {
            snooze(&mut thread, &until, &json!(now));
        }
        if matches!(
            kind,
            "thread.guest-message.dismiss" | "thread.guest-share.close"
        ) {
            crate::orchestration_attachments::cleanup_guest(
                &tx,
                id,
                &original["guestShare"],
                &thread["guestShare"],
            )?;
        }
        if thread["modelSelection"] != original["modelSelection"]
            && thread["modelSelection"].is_object()
        {
            tx.execute(
                "UPDATE orchestration_v2_projection_runs SET provider_instance_id=?2,
                   payload_json=json_set(payload_json,'$.modelSelection',json(?3),'$.providerInstanceId',?2)
                 WHERE thread_id=?1 AND status='queued'
                    AND json_extract(payload_json,'$.rs3FollowsThreadSelection')=1",
                params![id,thread["providerInstanceId"].as_str(),thread["modelSelection"].to_string()],
            ).map_err(sql)?;
        }
        let selection_event = matches!(
            event,
            "thread.provider-switched" | "thread.model-selection-updated"
        );
        let target_selection = selection_event.then(|| {
            (
                thread["providerInstanceId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                thread["modelSelection"].clone(),
                thread["runtimeMode"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                thread["worktreePath"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        });
        let sequence = if thread != original {
            if kind == "thread.metadata.update" && original["mode"] != thread["mode"] {
                let active_turn: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM orchestration_v2_projection_runs
                            WHERE thread_id = ?1
                              AND status IN ('starting', 'running', 'waiting')
                        )",
                        [id],
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                if active_turn {
                    return Err(
                        "Stop the active turn before switching between Chat and Code mode.".into(),
                    );
                }
            }
            if kind == "thread.metadata.update"
                && original["worktreePath"] != thread["worktreePath"]
                && cmd.get("expectedWorktreePath").is_none()
                && cmd.get("continuation").is_none()
            {
                let blocks_worktree_switch: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM orchestration_v2_projection_provider_session_bindings b
                            JOIN orchestration_v2_projection_provider_sessions s
                              ON s.provider_session_id = b.provider_session_id
                            WHERE b.thread_id = ?1
                              AND s.status NOT IN ('stopped', 'error')
                        ) AND EXISTS(
                            SELECT 1 FROM orchestration_v2_projection_runs
                            WHERE thread_id = ?1
                              AND status IN ('starting', 'running')
                        )",
                        [id],
                        |row| row.get(0),
                    )
                    .map_err(sql)?;
                if blocks_worktree_switch {
                    return Err(format!(
                        "Thread {id} has an active turn. Stop the current turn to switch worktrees."
                    ));
                }
            }
            tx.execute(
                "UPDATE orchestration_v2_projection_threads SET title = ?2, updated_at = ?3, archived_at = ?4,
                    deleted_at = ?5, runtime_mode = ?6, interaction_mode = ?7, provider_instance_id = ?8,
                    active_provider_thread_id = CASE WHEN ?9 THEN NULL ELSE active_provider_thread_id END,
                    payload_json = ?10 WHERE thread_id = ?1",
                params![id, thread["title"].as_str(), thread["updatedAt"].as_str(), thread["archivedAt"].as_str(),
                    thread["deletedAt"].as_str(), thread["runtimeMode"].as_str(), thread["interactionMode"].as_str(),
                    thread["providerInstanceId"].as_str(), event == "thread.provider-switched" || original["worktreePath"] != thread["worktreePath"], thread.to_string()],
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
            if event == "thread.settled" {
                crate::orchestration_settlement::enqueue_pending_settle_script_tx(
                    &tx, id, &payload,
                );
            }
            Database::append_thread_event(&tx, id, event, command, now, &payload).map_err(sql)?
        } else {
            sequence(&tx).map_err(sql)?
        };
        let sequence = if let Some((
            target_instance,
            target_model_selection,
            target_runtime_mode,
            target_workspace,
        )) = target_selection.as_ref()
        {
            let current_instance = original["providerInstanceId"].as_str().unwrap_or_default();
            let settings = match settings_override {
                Some(settings) => settings,
                None => loaded_settings.get_or_insert_with(|| load_settings_for_conn(&tx)),
            };
            let (current_driver, target_driver, current_continuation_key, target_continuation_key) =
                resolve_switch_drivers_and_keys(&tx, settings, current_instance, target_instance)?;
            crate::orchestration_runtime::detach_replaced_sessions(
                &tx,
                &crate::orchestration_runtime::SessionSwitch {
                    thread: id,
                    current_instance,
                    target_instance,
                    active_provider_thread_id: original["activeProviderThreadId"].as_str(),
                    current_model_selection: &original["modelSelection"],
                    target_model_selection,
                    current_runtime_mode: original["runtimeMode"].as_str().unwrap_or_default(),
                    target_runtime_mode,
                    current_workspace: original["worktreePath"].as_str().unwrap_or_default(),
                    target_workspace,
                    current_driver: current_driver.as_deref(),
                    target_driver: target_driver.as_deref(),
                    current_continuation_key: current_continuation_key.as_deref(),
                    target_continuation_key: target_continuation_key.as_deref(),
                    selection_transition: (current_instance == target_instance.as_str()).then_some(
                        crate::orchestration_runtime::SelectionTransition::ApplyOnNextTurn,
                    ),
                    reason: "Provider or model selection changed.",
                    command,
                    time: now,
                },
            )?
            .unwrap_or(sequence)
        } else {
            sequence
        };
        let sequence = if kind == "thread.metadata.update" && cmd["continuation"].is_object() {
            let input = &cmd["continuation"];
            let message = required(input, "messageId")?;
            let raw: String = tx.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",[id],|row|row.get(0)).map_err(sql)?;
            let current: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
            let (sequence, _) = Database::insert_user_turn(
                &tx, &current, id, message, input, command, "queued", now,
            )?;
            sequence
        } else {
            sequence
        };
        receipt(&tx, command, kind, id, now, sequence)?;
        tx.commit().map_err(sql)?;
        if matches!(kind, "thread.settle" | "thread.auto-settle") {
            crate::orchestration_settlement::notify_settled(id);
        } else if matches!(
            kind,
            "thread.snooze"
                | "thread.unsnooze"
                | "thread.auto-settle.set"
                | "thread.pin"
                | "thread.unpin"
                | "thread.archive"
                | "thread.unarchive"
                | "thread.unsettle"
                | "thread.pull-request.link"
                | "thread.pull-request.unlink"
                | "thread.pull-request-link.sync"
                | "thread.pull-request.sync"
                | "thread.pull-request.watch.cancel"
                | "thread.guest-message.dismiss"
                | "thread.guest-share.close"
        ) {
            crate::orchestration_settlement::wake();
        }
        Ok(sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_recovery_validation_checks_reset_settled_and_usage_limit_failure() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","runtimeMode":"full-access",
            "interactionMode":"default","providerInstanceId":"codex","updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        let (_, run_id) = db
            .add_user_message("t", "m1", &json!({"text":"Hi"}), "hi", "running", now)
            .unwrap();
        // Mark run failed with a structured usage_limit error item.
        {
            let conn = db.conn.lock().unwrap();
            let root_node: String = conn
                .query_row(
                    "SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs WHERE run_id=?1",
                    [&run_id],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE orchestration_v2_projection_runs SET status='failed', completed_at=?2,
                  payload_json=json_set(payload_json,'$.status','failed','$.completedAt',?2,'$.startedAt',?2)
                  WHERE run_id=?1",
                params![run_id, now],
            )
            .unwrap();
            let err_item = json!({
                "id":"err-1","threadId":"t","runId":run_id,"nodeId":root_node,"ordinal":99,"type":"error","status":"failed",
                "updatedAt":now,"failure":{"class":"usage_limit","resetAt":"2026-01-01T12:00:00Z"}
            });
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items
                  (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
                 VALUES ('err-1','t',?1,?2,99,'error','failed',?3,?4)",
                params![run_id, root_node, now, err_item.to_string()],
            )
            .unwrap();
        }
        // Past reset time with snooze=true is rejected.
        let past = db.thread_command(
            &json!({
                "type":"thread.metadata.update","commandId":"c-past","threadId":"t",
                "limitRecovery":{"runId":run_id,"resetAt":"2026-01-01T09:00:00Z","snooze":true}
            }),
            now,
        );
        assert!(past.unwrap_err().contains("reset time has passed"));

        // Mismatched reset time is rejected.
        let mismatch = db.thread_command(
            &json!({
                "type":"thread.metadata.update","commandId":"c-mismatch","threadId":"t",
                "limitRecovery":{"runId":run_id,"resetAt":"2026-01-01T13:00:00Z","snooze":true}
            }),
            now,
        );
        assert!(mismatch.unwrap_err().contains("provider limit changed"));

        // Valid recovery succeeds and snoozes until reset.
        let ok = db.thread_command(
            &json!({
                "type":"thread.metadata.update","commandId":"c-ok","threadId":"t",
                "limitRecovery":{"runId":run_id,"resetAt":"2026-01-01T12:00:00Z","snooze":true,"autoResume":true}
            }),
            now,
        );
        assert!(ok.is_ok());
        let thread = db.thread_payload("t").unwrap();
        assert_eq!(thread["snoozedUntil"], "2026-01-01T12:00:00Z");

        // Settled thread rejects limit recovery.
        db.thread_command(
            &json!({"type":"thread.settle","commandId":"c-settle","threadId":"t"}),
            now,
        )
        .unwrap();
        let settled = db.thread_command(
            &json!({
                "type":"thread.metadata.update","commandId":"c-settled","threadId":"t",
                "limitRecovery":{"runId":run_id,"resetAt":"2026-01-01T12:00:00Z","snooze":false}
            }),
            now,
        );
        assert!(settled.unwrap_err().contains("thread is settled"));
    }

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
    fn pull_request_keys_keep_custom_forge_authorities() {
        let key = |host, repository, number, url| {
            pr_key(&json!({"host":host,"repository":repository,"number":number,"url":url}))
        };
        assert_eq!(
            key(
                "forge.example",
                "team/repo",
                3,
                "https://forge.example:3000/team/repo/pulls/3"
            )
            .0,
            "forge.example:3000"
        );
        assert_eq!(
            key(
                "forge.example",
                "team/repo",
                3,
                "https://forge.example/team/repo/pulls/3"
            )
            .0,
            "forge.example"
        );
        assert_eq!(
            key(
                "forge.example",
                "team/repo",
                4,
                "https://forge.example:3000/team/repo/pulls/3"
            )
            .0,
            "forge.example"
        );
        assert_eq!(
            key(
                "github.com",
                "team/repo",
                3,
                "https://github.com/team/repo/pull/3"
            )
            .0,
            "github.com"
        );
        assert_eq!(
            key(
                "git.cafe",
                "team/repo",
                3,
                "https://git.cafe/team/repo/pulls/3"
            )
            .0,
            "git.cafe"
        );
    }

    #[test]
    fn pull_request_links_follow_dismissed_stack_members_like_typescript() {
        let link = |number: u64, source: &str| {
            json!({"host":"github.com","repository":"team/repo","number":number,"source":source,
                "url":format!("https://github.com/team/repo/pull/{number}"),
                "linkedAt":"then","snapshot":null,"stack":null})
        };
        let legacy = |number: u64| {
            json!({"projectId":"p","repository":"team/repo","number":number,
                "url":format!("https://github.com/team/repo/pull/{number}")})
        };
        let command = |kind: &str, number: u64, source: &str| {
            json!({"type":kind,"host":"github.com","repository":"team/repo","number":number,
                "url":format!("https://github.com/team/repo/pull/{number}"),"source":source})
        };
        let numbers = |thread: &Value| {
            thread["pullRequests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|link| (link["number"].as_u64().unwrap(), link["source"].clone()))
                .collect::<Vec<_>>()
        };

        // Linking a dismissed member again moves it to the end.
        let mut thread = json!({"pullRequests":[link(1, "stack-dismissed"), link(2, "manual")]});
        update_pr(
            &mut thread,
            &command("thread.pull-request.link", 1, "manual"),
            &json!("now"),
        )
        .unwrap();
        assert_eq!(
            numbers(&thread),
            vec![(2, json!("manual")), (1, json!("manual"))]
        );

        // Unlinking a dismissed member keeps its tombstone.
        let mut thread = json!({"pullRequests":[link(1, "stack-dismissed")]});
        update_pr(
            &mut thread,
            &command("thread.pull-request.unlink", 1, "manual"),
            &json!("now"),
        )
        .unwrap();
        assert_eq!(numbers(&thread), vec![(1, json!("stack-dismissed"))]);

        // A legacy link survives while a visible link names it, even when another link is unlinked.
        let mut thread = json!({"pullRequests":[link(1, "manual"), link(2, "manual")],
            "linkedPullRequest":legacy(1)});
        update_pr(
            &mut thread,
            &command("thread.pull-request.unlink", 2, "manual"),
            &json!("now"),
        )
        .unwrap();
        assert_eq!(thread["linkedPullRequest"], legacy(1));
        update_pr(
            &mut thread,
            &command("thread.pull-request.unlink", 1, "manual"),
            &json!("now"),
        )
        .unwrap();
        assert!(thread["linkedPullRequest"].is_null());

        // A legacy link without a visible link is cleared by a sync too.
        let mut thread =
            json!({"pullRequests":[link(1, "stack-dismissed")], "linkedPullRequest":legacy(1)});
        let mut sync = command("thread.pull-request-link.sync", 1, "manual");
        sync["snapshot"] = Value::Null;
        sync["stack"] = Value::Null;
        update_pr(&mut thread, &sync, &json!("now")).unwrap();
        assert!(thread["linkedPullRequest"].is_null());
    }
    #[test]
    #[test]
    fn legacy_pull_request_keys_follow_the_url_like_typescript() {
        let key = |repository: &str, number: u64, url: &str| {
            legacy_pr_key(
                &json!({"projectId":"p","repository":repository,"number":number,"url":url}),
            )
        };
        let expect = |host: &str, repository: &str, number: u64| {
            (host.to_owned(), repository.to_owned(), Some(number))
        };
        // GitHub links keep the stored repository and the URL host.
        assert_eq!(
            key("other/repo", 3, "https://github.com/team/repo/pull/3"),
            expect("github.com", "other/repo", 3)
        );
        // Forgejo links take the URL's repository and keep the port.
        assert_eq!(
            key(
                "other/repo",
                3,
                "https://forge.example:3000/team/repo/pulls/3"
            ),
            expect("forge.example:3000", "team/repo", 3)
        );
        assert_eq!(
            key("other/repo", 3, "https://git.example/team/repo/pulls/3"),
            expect("git.example", "team/repo", 3)
        );
        // A different number in the URL leaves the stored repository.
        assert_eq!(
            key("other/repo", 4, "https://git.example/team/repo/pulls/3"),
            expect("git.example", "other/repo", 4)
        );
        // Azure DevOps links take the URL's repository, with a port when it has one.
        assert_eq!(
            key(
                "x",
                3,
                "https://dev.azure.com/org/project/_git/repo/pullrequest/3"
            ),
            expect("dev.azure.com", "org/project/_git/repo", 3)
        );
        assert_eq!(
            key(
                "x",
                3,
                "https://dev.azure.com:8443/org/project/_git/repo/pullrequest/3"
            ),
            expect("dev.azure.com:8443", "org/project/_git/repo", 3)
        );
        assert_eq!(
            key(
                "x",
                3,
                "https://org.visualstudio.com/project/_git/repo/pullrequest/3"
            ),
            expect("dev.azure.com", "org/project/_git/repo", 3)
        );
        // TanStack Source links take the URL's repository without its companion suffix.
        assert_eq!(
            key(
                "@team/repo.private",
                3,
                "https://source.tanstack.com/@team/repo.private/pull/3"
            ),
            expect("source.tanstack.com", "team/repo", 3)
        );
        assert_eq!(
            key("team/repo", 3, "not a url"),
            expect("unknown", "team/repo", 3)
        );
        // Stored links keep an Azure DevOps port.
        assert_eq!(
            pr_key(
                &json!({"host":"dev.azure.com","repository":"org/project/_git/repo","number":3,
                "url":"https://dev.azure.com:8443/org/project/_git/repo/pullrequest/3"})
            )
            .0,
            "dev.azure.com:8443"
        );
    }

    fn pull_request_keys_unify_forge_aliases() {
        let key =
            |host, repository| pr_key(&json!({"host":host,"repository":repository,"number":5}));
        assert_eq!(
            key("source.tanstack.com", "@Org/Repo.private"),
            key("source.tanstack.com", "org/repo")
        );
        assert_eq!(
            key("altssh.gitlab.com", "org/subgroup/repo.git"),
            key("gitlab.com", "org/subgroup/repo")
        );
        assert_eq!(
            key("altssh.bitbucket.org", "org/repo.git"),
            key("bitbucket.org", "org/repo")
        );
        assert_eq!(
            key("ssh.dev.azure.com", "v3/org/project/repo.git"),
            key("org.visualstudio.com", "project/_git/repo.git")
        );
    }

    #[test]
    fn pull_request_sync_rejects_stale_workspace_and_preserves_a_legacy_branch_link() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00.000Z";
        db.mutate_project(
            &json!({"type":"project.create","commandId":"project","projectId":"p",
            "workspaceRoot":".","title":"Project"}),
            now,
        )
        .unwrap();
        let branch = json!({"projectId":"p","repository":"team/repo","number":1,"url":"https://git.cafe/team/repo/pull/1"});
        db.create_thread(
            &json!({"id":"t","projectId":"p","title":"Test","branch":"main",
            "providerInstanceId":"codex","runtimeMode":"full-access","interactionMode":"default",
            "updatedAt":now,"branchPullRequest":branch}),
            "create",
            now,
        )
        .unwrap();
        let mut sync = json!({"type":"thread.pull-request.sync","threadId":"t","commandId":"sync","projectId":"p",
            "snapshotSequence":db.max_sequence(),"expected":{"workspaceRoot":"other","branch":"main",
            "worktreePath":null,"linkedPullRequest":null,"branchPullRequest":branch},"branchPullRequest":branch});
        assert!(db.thread_command(&sync, now).is_err());
        sync["expected"]["workspaceRoot"] = json!(".");
        db.thread_command(&sync, now).unwrap();
        db.thread_command(
            &json!({"type":"thread.pull-request.link","threadId":"t","commandId":"link",
            "host":"git.cafe","repository":"team/repo","number":2,
            "url":"https://git.cafe/team/repo/pull/2","source":"manual"}),
            now,
        )
        .unwrap();
        let thread = db.thread_payload("t").unwrap();
        assert_eq!(
            thread["pullRequests"][0]["url"],
            "https://git.cafe/team/repo/pulls/1"
        );
        assert_eq!(
            thread["pullRequests"][1]["url"],
            "https://git.cafe/team/repo/pulls/2"
        );
    }

    #[test]
    fn joining_a_sleeping_group_inherits_its_latest_wake() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00.000Z";
        let latest = "2026-01-02T10:00:00.000Z";
        let group = json!({"id":"group","title":"Test group"});
        for (id, until) in [
            ("first", Some("2026-01-01T11:00:00.000Z")),
            ("second", Some(latest)),
            ("joining", None),
        ] {
            db.create_thread(&json!({"id":id,"projectId":"project","title":"Test",
                "providerInstanceId":"codex","runtimeMode":"full-access","interactionMode":"default",
                "updatedAt":now,"group":until.map(|_|group.clone()),"snoozedUntil":until}),id,now).unwrap();
        }
        db.thread_command(&json!({"type":"thread.group.set","commandId":"join","threadId":"joining","group":group}),now).unwrap();
        assert_eq!(
            db.thread_payload("joining").unwrap()["snoozedUntil"],
            latest
        );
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

    #[test]
    fn rewatch_resets_remarks_and_wakes_while_keeping_baseline() {
        let db = Database::open_in_memory();
        let t1 = "2026-01-01T10:00:00.000Z";
        let t2 = "2026-01-01T11:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t","projectId":"p","title":"Test","providerInstanceId":"codex",
                "runtimeMode":"full-access","interactionMode":"default","updatedAt":t1,
                "pullRequests":[{
                    "host":"github.com","repository":"org/repo","number":1,
                    "url":"https://github.com/org/repo/pull/1","source":"manual",
                    "snapshot":{"state":"open","checksState":"pending"},
                    "endedWatch":{
                        "startedAt":t1,"headSha":"abc","failedChecks":["lint"],
                        "passedChecks":["unit"],"passed":false,"conflicting":true,
                        "rebaseRequired":true,"awaitingBaseline":"all",
                        "remarksThrough":t1,"remarkIds":["c1"],"wakes":10,
                        "approvalAnnounced":true
                    }
                }]
            }),
            "create",
            t1,
        )
        .unwrap();
        db.thread_command(
            &json!({
                "type":"thread.pull-request.watch","commandId":"rewatch","threadId":"t",
                "host":"github.com","repository":"org/repo","number":1,
                "watching":true,"until":"merged","expectedEndedWatch":t1
            }),
            t2,
        )
        .unwrap();
        let watch = db.thread_payload("t").unwrap()["pullRequests"][0]["watch"].clone();
        assert_eq!(watch["startedAt"], t2);
        assert_eq!(watch["headSha"], "abc");
        assert_eq!(watch["failedChecks"], json!(["lint"]));
        assert_eq!(watch["passedChecks"], json!(["unit"]));
        assert_eq!(watch["conflicting"], true);
        assert_eq!(watch["rebaseRequired"], true);
        assert_eq!(watch["approvalAnnounced"], true);
        assert_eq!(watch["checksPending"], true);
        assert_eq!(watch["remarksThrough"], t2);
        assert_eq!(watch["remarkIds"], json!([]));
        assert_eq!(watch["wakes"], 0);
        assert_eq!(watch["until"], "merged");
    }

    #[test]
    fn tool_overrides_noop_is_allowed_while_busy() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t","projectId":"p","title":"Test","providerInstanceId":"codex",
                "runtimeMode":"full-access","interactionMode":"default","updatedAt":now
            }),
            "create",
            now,
        )
        .unwrap();
        db.add_user_message("t", "m1", &json!({"text":"Hi"}), "msg", "running", now)
            .unwrap();
        assert!(db
            .thread_command(
                &json!({
                    "type":"thread.tool-overrides.set","commandId":"noop","threadId":"t",
                    "toolOverrides":{"mcpServers":{},"skills":{}}
                }),
                now,
            )
            .is_ok());
        assert!(db
            .thread_command(
                &json!({
                    "type":"thread.tool-overrides.set","commandId":"change","threadId":"t",
                    "toolOverrides":{"skills":{"fmt":false}}
                }),
                now,
            )
            .is_err());
    }

    #[test]
    fn pr_watch_omits_checks_pending_when_false() {
        let db = Database::open_in_memory();
        let now = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t","projectId":"p","title":"Test","providerInstanceId":"codex",
                "runtimeMode":"full-access","interactionMode":"default","updatedAt":now,
                "pullRequests":[{
                    "host":"github.com","repository":"org/repo","number":1,
                    "url":"https://github.com/org/repo/pull/1","source":"manual","linkedAt":now,
                    "snapshot":{"checksState":"pending"},
                    "endedWatch":{"startedAt":now,"checksPending":true}
                }]
            }),
            "create",
            now,
        )
        .unwrap();
        db.thread_command(
            &json!({
                "type":"thread.pull-request.watch","commandId":"watch-false","threadId":"t",
                "host":"github.com","repository":"org/repo","number":1,
                "watching":true,"checksPending":false
            }),
            now,
        )
        .unwrap();
        let watch = db.thread_payload("t").unwrap()["pullRequests"][0]["watch"].clone();
        assert!(watch.get("checksPending").is_none());

        db.thread_command(
            &json!({
                "type":"thread.pull-request.watch","commandId":"watch-true-existing","threadId":"t",
                "host":"github.com","repository":"org/repo","number":1,
                "watching":true,"checksPending":true
            }),
            now,
        )
        .unwrap();
        let watch = db.thread_payload("t").unwrap()["pullRequests"][0]["watch"].clone();
        assert!(watch.get("checksPending").is_none());

        db.thread_command(
            &json!({
                "type":"thread.pull-request.watch","commandId":"watch-new-true","threadId":"t",
                "host":"github.com","repository":"org/repo","number":2,
                "watching":true,"checksPending":true,
                "link":{"host":"github.com","repository":"org/repo","number":2,"url":"https://github.com/org/repo/pull/2","source":"manual"}
            }),
            now,
        )
        .unwrap();
        let watch = db.thread_payload("t").unwrap()["pullRequests"][1]["watch"].clone();
        assert_eq!(watch["checksPending"], true);
    }

    fn seed_switch_session(
        db: &Database,
        session_id: &str,
        thread_id: &str,
        instance_id: &str,
        driver: &str,
        time: &str,
    ) {
        let conn = db.conn.lock().unwrap();
        let payload = json!({
            "id": session_id,
            "provider": driver,
            "driver": driver,
            "providerInstanceId": instance_id,
            "status": "running",
            "threadIds": [thread_id],
            "updatedAt": time,
        });
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_sessions
                (provider_session_id, provider, driver, provider_instance_id, status, updated_at, payload_json)
             VALUES (?1, ?2, ?2, ?3, 'running', ?4, ?5)",
            params![session_id, driver, instance_id, time, payload.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_session_bindings
                (provider_session_id, thread_id)
             VALUES (?1, ?2)",
            params![session_id, thread_id],
        )
        .unwrap();
    }

    fn switch_session_status(db: &Database, session_id: &str) -> String {
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM orchestration_v2_projection_provider_sessions WHERE provider_session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn thread_bindings(db: &Database, thread_id: &str) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT provider_session_id
                 FROM orchestration_v2_projection_provider_session_bindings
                 WHERE thread_id = ?1
                 ORDER BY provider_session_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([thread_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn provider_switch_shared_codex_home_keeps_peer_sessions() {
        let db = Database::open_in_memory();
        let t_old = "2026-01-01T10:00:00.000Z";
        let t_new = "2026-01-01T10:00:01.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"codex-a",
                "modelSelection":{"instanceId":"codex-a","model":"gpt-5.1"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t_old
            }),
            "create",
            t_old,
        )
        .unwrap();
        seed_switch_session(&db, "s-peer", "t1", "codex-a", "codex", t_old);
        seed_switch_session(&db, "s-current", "t1", "codex-a", "codex", t_new);
        seed_switch_session(&db, "s-other", "t1", "codex-b", "codex", t_old);

        let shared = std::env::temp_dir().join("rs3-shared-codex-home");
        let shadow = std::env::temp_dir().join("rs3-shadow-codex-home");
        let settings = json!({
            "providerInstances": {
                "codex-a": {
                    "driver": "codex",
                    "config": { "homePath": shared.to_string_lossy() }
                },
                "codex-b": {
                    "driver": "codex",
                    "config": {
                        "homePath": shared.to_string_lossy(),
                        "shadowHomePath": shadow.to_string_lossy()
                    }
                }
            }
        });

        db.thread_command_with_settings(
            &json!({
                "type":"provider.switch","commandId":"sw-shared-codex","threadId":"t1",
                "modelSelection":{"instanceId":"codex-b","model":"gpt-5.1"}
            }),
            &settings,
            t_new,
        )
        .unwrap();

        assert_eq!(switch_session_status(&db, "s-current"), "stopped");
        assert_eq!(switch_session_status(&db, "s-peer"), "running");
        assert_eq!(switch_session_status(&db, "s-other"), "running");
        assert_eq!(thread_bindings(&db, "t1"), vec!["s-other", "s-peer"]);
    }

    #[test]
    fn provider_switch_different_codex_homes_releases_other_instances() {
        let db = Database::open_in_memory();
        let t_old = "2026-01-01T10:00:00.000Z";
        let t_new = "2026-01-01T10:00:01.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"codex-a",
                "modelSelection":{"instanceId":"codex-a","model":"gpt-5.1"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t_old
            }),
            "create",
            t_old,
        )
        .unwrap();
        seed_switch_session(&db, "s-peer", "t1", "codex-a", "codex", t_old);
        seed_switch_session(&db, "s-current", "t1", "codex-a", "codex", t_new);
        seed_switch_session(&db, "s-other", "t1", "codex-b", "codex", t_old);

        let home_a = std::env::temp_dir().join("rs3-codex-home-a");
        let home_b = std::env::temp_dir().join("rs3-codex-home-b");
        let settings = json!({
            "providerInstances": {
                "codex-a": {
                    "driver": "codex",
                    "config": { "homePath": home_a.to_string_lossy() }
                },
                "codex-b": {
                    "driver": "codex",
                    "config": { "homePath": home_b.to_string_lossy() }
                }
            }
        });

        db.thread_command_with_settings(
            &json!({
                "type":"provider.switch","commandId":"sw-diff-codex","threadId":"t1",
                "modelSelection":{"instanceId":"codex-b","model":"gpt-5.1"}
            }),
            &settings,
            t_new,
        )
        .unwrap();

        assert_eq!(switch_session_status(&db, "s-current"), "stopped");
        assert_eq!(switch_session_status(&db, "s-peer"), "stopped");
        assert_eq!(switch_session_status(&db, "s-other"), "running");
        assert_eq!(thread_bindings(&db, "t1"), vec!["s-other"]);
    }

    #[test]
    fn provider_switch_shared_claude_home_keeps_peer_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "rs3-claude-shared-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real_home = dir.join("real");
        let nested = real_home.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let via_parent = nested.join("..");

        let db = Database::open_in_memory();
        let t_old = "2026-01-01T10:00:00.000Z";
        let t_new = "2026-01-01T10:00:01.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"claude-a",
                "modelSelection":{"instanceId":"claude-a","model":"claude-sonnet-4-5"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t_old
            }),
            "create",
            t_old,
        )
        .unwrap();
        seed_switch_session(&db, "s-peer", "t1", "claude-a", "claudeAgent", t_old);
        seed_switch_session(&db, "s-current", "t1", "claude-a", "claudeAgent", t_new);
        seed_switch_session(&db, "s-other", "t1", "claude-b", "claudeAgent", t_old);

        let settings = json!({
            "providerInstances": {
                "claude-a": {
                    "driver": "claudeAgent",
                    "config": { "homePath": real_home.to_string_lossy() }
                },
                "claude-b": {
                    "driver": "claudeAgent",
                    "config": { "homePath": via_parent.to_string_lossy() }
                }
            }
        });

        db.thread_command_with_settings(
            &json!({
                "type":"provider.switch","commandId":"sw-shared-claude","threadId":"t1",
                "modelSelection":{"instanceId":"claude-b","model":"claude-sonnet-4-5"}
            }),
            &settings,
            t_new,
        )
        .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(switch_session_status(&db, "s-current"), "stopped");
        assert_eq!(switch_session_status(&db, "s-peer"), "running");
        assert_eq!(switch_session_status(&db, "s-other"), "running");
        assert_eq!(thread_bindings(&db, "t1"), vec!["s-other", "s-peer"]);
    }

    #[test]
    fn model_selection_same_instance_allowed_while_active_or_pending_request() {
        let db = Database::open_in_memory();
        let t = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"codex",
                "modelSelection":{"instanceId":"codex","model":"gpt-5"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t
            }),
            "create",
            t,
        )
        .unwrap();
        seed_switch_session(&db, "s1", "t1", "codex", "codex", t);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id)
                 VALUES ('r1', 't1', 1, 'codex', 'running', ?1, '{}', 'codex')",
                [t],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runtime_requests
                 (runtime_request_id, thread_id, node_id, kind, status, created_at, payload_json)
                 VALUES ('req1', 't1', 'n1', 'approval', 'pending', ?1, '{}')",
                [t],
            )
            .unwrap();
        }

        let seq = db
            .thread_command(
                &json!({
                    "type":"thread.model-selection.set","commandId":"ms-same","threadId":"t1",
                    "modelSelection":{"instanceId":"codex","model":"gpt-5.1"}
                }),
                t,
            )
            .unwrap();
        assert!(seq > 0);
        assert_eq!(
            db.thread_payload("t1").unwrap()["modelSelection"]["model"],
            "gpt-5.1"
        );
        assert_eq!(switch_session_status(&db, "s1"), "running");
    }

    #[test]
    fn model_selection_instance_change_rejects_active_run_but_allows_pending_request_alone() {
        let db = Database::open_in_memory();
        let t = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"codex",
                "modelSelection":{"instanceId":"codex","model":"gpt-5"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t
            }),
            "create",
            t,
        )
        .unwrap();
        seed_switch_session(&db, "s1", "t1", "codex", "codex", t);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id)
                 VALUES ('r1', 't1', 1, 'codex', 'running', ?1, '{}', 'codex')",
                [t],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runtime_requests
                 (runtime_request_id, thread_id, node_id, kind, status, created_at, payload_json)
                 VALUES ('req1', 't1', 'n1', 'approval', 'pending', ?1, '{}')",
                [t],
            )
            .unwrap();
        }

        let err = db
            .thread_command(
                &json!({
                    "type":"thread.model-selection.set","commandId":"ms-diff-busy","threadId":"t1",
                    "modelSelection":{"instanceId":"claudeAgent","model":"claude-sonnet-4-5"}
                }),
                t,
            )
            .unwrap_err();
        assert!(err.contains("current work finishes"));

        // Completing the run leaves only the pending runtime request; TS only checks isActiveRun.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='r1'",
                [],
            )
            .unwrap();
        }
        let seq = db
            .thread_command(
                &json!({
                    "type":"provider.switch","commandId":"ms-diff-after","threadId":"t1",
                    "modelSelection":{"instanceId":"claudeAgent","model":"claude-sonnet-4-5"}
                }),
                t,
            )
            .unwrap();
        assert!(seq > 0);
        assert_eq!(
            db.thread_payload("t1").unwrap()["providerInstanceId"],
            "claudeAgent"
        );
    }

    #[test]
    fn metadata_worktree_switch_rejects_active_turn_on_live_session() {
        let db = Database::open_in_memory();
        let t = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"codex",
                "modelSelection":{"instanceId":"codex","model":"gpt-5"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t
            }),
            "create",
            t,
        )
        .unwrap();
        seed_switch_session(&db, "s1", "t1", "codex", "codex", t);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id)
                 VALUES ('r1', 't1', 1, 'codex', 'running', ?1, '{}', 'codex')",
                [t],
            )
            .unwrap();
        }

        // Plain worktree switch during active turn on a live session is rejected.
        let err = db
            .thread_command(
                &json!({
                    "type":"thread.metadata.update","commandId":"wt-busy","threadId":"t1",
                    "worktreePath":"/repo-2"
                }),
                t,
            )
            .unwrap_err();
        assert_eq!(
            err,
            "Thread t1 has an active turn. Stop the current turn to switch worktrees."
        );
        assert_eq!(db.thread_payload("t1").unwrap()["worktreePath"], "/repo");

        // Non-worktree metadata updates (e.g. title) still succeed.
        assert!(
            db.thread_command(
                &json!({
                    "type":"thread.metadata.update","commandId":"title-ok","threadId":"t1",
                    "title":"Renamed"
                }),
                t,
            )
            .unwrap()
                > 0
        );

        // Compare-and-set handoff with expectedWorktreePath is allowed.
        assert!(
            db.thread_command(
                &json!({
                    "type":"thread.metadata.update","commandId":"wt-cas","threadId":"t1",
                    "expectedWorktreePath":"/repo","worktreePath":"/repo-2"
                }),
                t,
            )
            .unwrap()
                > 0
        );
        assert_eq!(db.thread_payload("t1").unwrap()["worktreePath"], "/repo-2");
    }

    #[test]
    fn model_selection_acp_rejects_model_switch_without_capability() {
        let db = Database::open_in_memory();
        let t = "2026-01-01T10:00:00.000Z";
        db.create_thread(
            &json!({
                "id":"t1","projectId":"p","title":"Test","providerInstanceId":"agy",
                "modelSelection":{"instanceId":"agy","model":"model-a"},
                "runtimeMode":"full-access","interactionMode":"default","worktreePath":"/repo",
                "updatedAt":t
            }),
            "create",
            t,
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let payload = json!({
                "id": "s1",
                "provider": "antigravity",
                "driver": "antigravity",
                "providerInstanceId": "agy",
                "status": "running",
                "threadIds": ["t1"],
                "updatedAt": t,
                "capabilities": {"sessions": {"supportsModelSwitchInSession": false}},
            });
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_sessions
                    (provider_session_id, provider, driver, provider_instance_id, status, updated_at, payload_json)
                 VALUES ('s1', 'antigravity', 'antigravity', 'agy', 'running', ?1, ?2)",
                params![t, payload.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_session_bindings
                    (provider_session_id, thread_id)
                 VALUES ('s1', 't1')",
                [],
            )
            .unwrap();
        }
        let err = db
            .thread_command(
                &json!({
                    "type":"thread.model-selection.set","commandId":"acp-reject","threadId":"t1",
                    "modelSelection":{"instanceId":"agy","model":"model-b"}
                }),
                t,
            )
            .unwrap_err();
        assert_eq!(
            err,
            "The active ACP session does not expose a model-switch capability."
        );
    }
}
