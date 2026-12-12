use crate::rpc::{chunk, success, Out, ReqId};
use crate::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

fn safe_remote(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let (host, path) = if let Some((scheme, rest)) = raw.split_once("://") {
        if !matches!(scheme, "http" | "https" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?, path)
    } else {
        let (authority, path) = raw.split_once(':')?;
        if authority.len() < 2 || authority.contains(['\\', '/']) {
            return None;
        }
        (authority.rsplit('@').next()?, path)
    };
    let path = path.split(['?', '#']).next()?.trim_matches('/');
    if host.is_empty()
        || path.is_empty()
        || host.contains(['?', '#', ' ', '\\'])
        || path.contains(['\\', '\n', '\r'])
    {
        return None;
    }
    Some((host.to_ascii_lowercase(), path.to_owned()))
}

fn identity(project: &Value) -> Option<Value> {
    let root = Path::new(project["workspaceRoot"].as_str()?);
    if !root.is_dir() {
        return None;
    }
    let run = |arguments: &[&str]| {
        let output = crate::orchestration_checkpoints::git(root)
            .args(arguments)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let root = run(&["rev-parse", "--show-toplevel"])?;
    let names = run(&["remote"])?;
    let preferred = if names.lines().any(|name| name == "upstream") {
        "upstream"
    } else if names.lines().any(|name| name == "origin") {
        "origin"
    } else {
        names.lines().next()?
    };
    let property = format!("remote.{preferred}.url");
    let (host, path) = safe_remote(&run(&["config", "--get", &property])?)?;
    let display = path.strip_suffix(".git").unwrap_or(&path);
    let canonical = format!("{}/{}", host, display.to_ascii_lowercase());
    let mut identity = json!({
        "canonicalKey":canonical,"locator":{"source":"git-remote","remoteName":preferred,"remoteUrl":format!("https://{host}/{path}")},
        "rootPath":root,"displayName":display,
        "owner":display.split('/').next().unwrap_or_default(),"name":display.rsplit('/').next().unwrap_or_default(),
    });
    let forge = match host.as_str() {
        "github.com" => Some("github"),
        "gitlab.com" => Some("gitlab"),
        "bitbucket.org" => Some("bitbucket"),
        "codeberg.org" => Some("forgejo"),
        _ => None,
    };
    if let Some(forge) = forge {
        identity["provider"] = json!(forge);
    }
    if preferred != "origin" {
        if let Some((origin_host, origin_path)) =
            run(&["config", "--get", "remote.origin.url"]).and_then(|raw| safe_remote(&raw))
        {
            let display = origin_path.strip_suffix(".git").unwrap_or(&origin_path);
            let key = format!("{}/{}", origin_host, display.to_ascii_lowercase());
            if key != canonical {
                identity["origin"] = json!({"canonicalKey":key,"displayName":display,"remoteUrl":format!("https://{origin_host}/{origin_path}")});
            }
        }
    }
    Some(identity)
}

pub(crate) fn projects(state: &AppState) -> Vec<Value> {
    state
        .db
        .projects()
        .into_iter()
        .map(|mut project| {
            if let Some(identity) = identity(&project) {
                project["repositoryIdentity"] = identity;
            }
            project
        })
        .collect()
}

pub(crate) fn identities(projects: &[Value]) -> String {
    let mut digest = Sha256::new();
    for project in projects {
        digest.update(json!([project["id"], project["repositoryIdentity"]]).to_string());
    }
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

fn plan(state: &AppState, after: i64, head: i64) -> Option<Vec<(String, String, i64)>> {
    if after < 0 || after > head {
        return None;
    }
    if after == head {
        return Some(Vec::new());
    }
    let conn = state.db.conn.lock().unwrap();
    let pruned: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_sequence),0) FROM orchestration_v2_projection_metadata WHERE projection_name='event-log-pruned-through'",
        [],|row| row.get(0),
    ).ok()?;
    if after < pruned {
        return None;
    }
    let mut query = conn.prepare(
        "SELECT aggregate_kind,stream_id,MAX(sequence) FROM orchestration_events
           WHERE sequence>?1 AND sequence<=?2 AND (aggregate_kind='project' OR (aggregate_kind='thread' AND application_event_version=2))
           GROUP BY aggregate_kind,stream_id ORDER BY MAX(sequence) LIMIT 5001",
    ).ok()?;
    let rows = query
        .query_map(params![after, head], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (rows.len() <= 5000
        && rows
            .last()
            .is_some_and(|(_, _, sequence)| *sequence == head))
    .then_some(rows)
}

pub(crate) fn resumable(state: &AppState, after: i64, head: i64) -> bool {
    plan(state, after, head).is_some()
}

pub(crate) fn subscribe(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    input: Value,
) {
    let mut changes = state.shell_changes.subscribe();
    let head = state.db.max_sequence();
    let after = input["afterSequence"].as_i64();
    let mut initial = Vec::new();
    if let Some(replay) = after.and_then(|after| plan(state, after, head)) {
        for (kind, key, sequence) in replay {
            if kind == "project" {
                initial.push(match state.db.project(&key) {
                    Some(mut project) => {
                        if let Some(identity) = identity(&project) {
                            project["repositoryIdentity"] = identity;
                        }
                        json!({"kind":"project.updated","sequence":sequence,"project":project})
                    }
                    None => json!({"kind":"project.removed","sequence":sequence,"projectId":key}),
                });
            } else if let Some(thread) = state.db.thread_shell(&key) {
                let location = if thread["archivedAt"].is_null() {
                    "active"
                } else {
                    "archive"
                };
                initial.push(json!({"kind":"thread.updated","sequence":sequence,"location":location,"thread":thread}));
            } else {
                for location in ["active", "archive"] {
                    initial.push(json!({"kind":"thread.removed","sequence":sequence,"location":location,"threadId":key}));
                }
            }
        }
    } else if after.is_some() && input["httpSnapshotFallback"] == true {
        let _ = tx.send(chunk(&id, vec![json!({"kind":"snapshot-required"})]));
        let _ = tx.send(success(&id, Value::Null));
        return;
    } else {
        let options: HashMap<_, _> = ["omitIdleSubagents", "omitOlderSettled"]
            .into_iter()
            .filter(|key| input[*key] == true)
            .map(|key| (key.into(), "1".into()))
            .collect();
        let data = crate::orchestration_http::active_snapshot(state, &options, head);
        let mut data = crate::orchestration_wire::shell(
            data,
            input["compactShell"] == true,
            input["compactIds"] == true,
            &["projects", "threads", "archivedThreads"],
        );
        let mut item = json!({"kind":"snapshot"});
        if let Some(data) = data.as_object_mut() {
            for field in ["compactShell", "ids"] {
                if let Some(value) = data.remove(field) {
                    item[field] = value;
                }
            }
            data.remove("projectIdentities");
        }
        item["snapshot"] = data;
        initial.push(item);
    }
    if input["requestCompletionMarker"] == true {
        initial.push(json!({"kind":"synchronized","throughSequence":head}));
    } else if initial.is_empty() {
        initial.push(json!({"kind":"cursor","sequence":head}));
    }
    if tx.send(chunk(&id, initial)).is_err() {
        return;
    }
    let queue = tx.clone();
    let request = id.clone();
    let handle = tokio::spawn(async move {
        loop {
            match changes.recv().await {
                Ok(item)
                    if item["sequence"]
                        .as_i64()
                        .is_some_and(|sequence| sequence <= head) => {}
                Ok(item) => {
                    if queue.send(chunk(&request, vec![item])).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = queue.send(chunk(&request, vec![json!({"kind":"snapshot-required"})]));
                    let _ = queue.send(success(&request, Value::Null));
                    break;
                }
                Err(_) => break,
            }
        }
    });
    streams.insert(id, handle);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_and_query_are_excluded_from_identity() {
        assert_eq!(
            safe_remote("https://example-user@example.test/group/repo.git?key=example"),
            Some(("example.test".into(), "group/repo.git".into()))
        );
        assert_eq!(
            safe_remote("git@example.test:group/repo.git"),
            Some(("example.test".into(), "group/repo.git".into()))
        );
        assert!(safe_remote("C:\\workspace\\repo").is_none());
    }
}
