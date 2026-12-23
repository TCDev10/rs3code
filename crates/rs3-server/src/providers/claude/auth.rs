use super::process::{string, Instance};
use crate::auth::{iso, now_ms};
use crate::rpc::{chunk, failure, success, Out, ReqId};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

const TIMEOUT: Duration = Duration::from_secs(300);

enum Input {
    Code(String),
    Cancel,
}

struct Flow {
    owner: String,
    group: String,
    state: Value,
    control: Option<mpsc::UnboundedSender<Input>>,
}

pub(super) struct AuthFlows {
    flows: Mutex<HashMap<String, Flow>>,
    pub(super) logging_out: Mutex<HashSet<String>>,
    changes: broadcast::Sender<String>,
}

impl AuthFlows {
    pub fn new() -> Self {
        Self {
            flows: Mutex::default(),
            logging_out: Mutex::default(),
            changes: broadcast::channel(32).0,
        }
    }

    fn snapshot(&self, id: &str, owner: &str) -> Value {
        self.flows
            .lock()
            .unwrap()
            .get(id)
            .filter(|flow| flow.owner == owner)
            .map(|flow| flow.state.clone())
            .unwrap_or_else(|| idle(id))
    }

    fn update(&self, id: &str, flow_id: &str, f: impl FnOnce(&mut Value)) {
        let mut flows = self.flows.lock().unwrap();
        if let Some(flow) = flows
            .get_mut(id)
            .filter(|flow| flow.state["flowId"] == flow_id)
        {
            if flow.state["phase"] != "cancelled" {
                f(&mut flow.state);
                let _ = self.changes.send(id.to_owned());
            }
        }
    }

    fn finish(&self, id: &str, flow_id: &str, result: Result<(), &str>) {
        let mut flows = self.flows.lock().unwrap();
        if let Some(flow) = flows
            .get_mut(id)
            .filter(|flow| flow.state["flowId"] == flow_id)
        {
            flow.control = None;
            if flow.state["phase"] != "cancelled" {
                settle(
                    &mut flow.state,
                    if result.is_ok() {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    result.err().unwrap_or("Signed in to Claude Code."),
                );
            }
            let _ = self.changes.send(id.to_owned());
        }
    }
}

fn idle(id: &str) -> Value {
    json!({"instanceId":id,"phase":"idle","flowId":null,"authorizationUrl":null,"expiresAt":null,
    "message":null,"interaction":null,"credentialOwner":"provider","methods":[
        {"id":"claudeai","name":"Claude subscription","description":"Use a Claude Pro, Max, Team, or Enterprise plan.","type":"agent"},
        {"id":"console","name":"Anthropic Console","description":"Use API usage billing from an Anthropic Console account.","type":"agent"},
        {"id":"sso","name":"Single sign-on","description":"Use your organization's SSO.","type":"agent"}
    ]})
}

fn settle(state: &mut Value, phase: &str, message: &str) {
    state["phase"] = json!(phase);
    state["expiresAt"] = Value::Null;
    state["authorizationUrl"] = Value::Null;
    state["interaction"] = Value::Null;
    state["message"] = json!(message);
}

fn sign_in_url(line: &str) -> Option<&str> {
    let candidate = line.trim();
    if candidate.len() > 16_384
        || candidate
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let url = url::Url::parse(candidate).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && ["claude.ai", "claude.com", "anthropic.com"]
            .iter()
            .any(|domain| {
                host == *domain
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }))
    .then_some(candidate)
}

fn code(value: &Value) -> Result<String, &'static str> {
    let code =
        string(value, "callbackUrl").ok_or("Paste the code that Claude shows, then try again.")?;
    if code.len() > 4096 || code.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Paste the code that Claude shows, then try again.");
    }
    Ok(code.to_owned())
}

pub(crate) fn ticket_owner(state: &AppState, ticket: &str) -> Option<String> {
    state
        .auth
        .ticket_session_id(ticket)
        .filter(|id| state.db.session_active(id))
}

async fn login(
    state: &AppState,
    instance: &Instance,
    flow_id: &str,
    method: &str,
    server_callback: bool,
    mut controls: mpsc::UnboundedReceiver<Input>,
) -> Result<(), &'static str> {
    let temp = tempfile::Builder::new()
        .prefix("rs3-claude-login-")
        .tempdir()
        .map_err(|_| "Could not prepare Claude Code sign-in.")?;
    let capture = server_callback && !cfg!(windows);
    let mut command = instance.command(temp.path());
    command.env("BROWSER", "true");
    #[cfg(unix)]
    if capture {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let helper = temp.path().join("browser");
        std::fs::OpenOptions::new().create_new(true).write(true).mode(0o700).open(&helper)
            .and_then(|mut file| file.write_all(b"#!/bin/sh\numask 077\nprintf '%s\\n' \"$1\" > \"$RS3_CLAUDE_BROWSER_CAPTURE.partial\" && mv \"$RS3_CLAUDE_BROWSER_CAPTURE.partial\" \"$RS3_CLAUDE_BROWSER_CAPTURE\"\n"))
            .map_err(|_| "Could not prepare Claude Code sign-in.")?;
        command
            .env("BROWSER", helper)
            .env("RS3_CLAUDE_BROWSER_CAPTURE", temp.path().join("url"));
    }
    let mut child = command
        .args(["auth", "login", &format!("--{method}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Could not start Claude Code sign-in.")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or("Claude Code sign-in has no input stream.")?;
    let mut lines = BufReader::new(
        child
            .stdout
            .take()
            .ok_or("Claude Code sign-in has no output stream.")?,
    )
    .lines();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut showing = false;
    let mut eof = false;
    let deadline = tokio::time::sleep(TIMEOUT);
    tokio::pin!(deadline);
    let show = |url: &str| {
        state.claude.auth.update(&instance.id, flow_id, |flow| {
            flow["phase"] = json!("waiting");
            flow["authorizationUrl"] = json!(url);
            flow["interaction"] = json!({"type":"browser","id":flow_id,"url":url,
                "requiresConsent":false,"acceptsCallback":!capture});
        });
    };
    let exited = loop {
        tokio::select! {
            _ = &mut deadline => return Err("Claude Code sign-in expired. Start sign-in again."),
            input = controls.recv() => match input {
                Some(Input::Code(code)) => {
                    let write = async {
                        stdin.write_all(code.as_bytes()).await?;
                        stdin.write_all(b"\n").await
                    };
                    tokio::time::timeout(Duration::from_secs(3), write).await
                        .map_err(|_| "Claude Code did not accept the sign-in code.")?
                        .map_err(|_| "Claude Code stopped before accepting the sign-in code.")?;
                }
                Some(Input::Cancel) | None => {
                    let _ = child.kill().await;
                    return Err("Sign-in cancelled.");
                }
            },
            _ = tick.tick(), if capture && !showing => {
                if let Ok(url) = std::fs::read_to_string(temp.path().join("url")) {
                    if let Some(url) = sign_in_url(&url) { show(url); showing = true; }
                }
            }
            line = lines.next_line(), if !eof => match line {
                Ok(Some(line)) if !capture && !showing => {
                    if let Some(url) = sign_in_url(&line) { show(url); showing = true; }
                }
                Ok(Some(_)) => {}
                _ => eof = true,
            },
            result = child.wait() => break result.map_err(|_| "Claude Code sign-in stopped unexpectedly.")?,
        }
    };
    state.claude.auth.update(&instance.id, flow_id, |flow| {
        flow["phase"] = json!("verifying");
        flow["authorizationUrl"] = Value::Null;
        flow["interaction"] = Value::Null;
    });
    if !exited.success() {
        return Err("Claude Code could not finish sign-in. Start sign-in again.");
    }
    if instance
        .auth_status()
        .await
        .is_some_and(|status| status["loggedIn"] == true)
    {
        Ok(())
    } else {
        Err("Claude Code did not report a signed-in account. Start sign-in again.")
    }
}

fn start(
    state: &Arc<AppState>,
    instance: Instance,
    owner: &str,
    payload: &Value,
) -> Result<Value, &'static str> {
    let method = match string(payload, "methodId").unwrap_or("claudeai") {
        method @ ("claudeai" | "console" | "sso") => method.to_owned(),
        _ => return Err("This Claude sign-in method is unavailable."),
    };
    let auth = &state.claude.auth;
    let group = instance.group();
    let signing_out = auth.logging_out.lock().unwrap();
    let mut flows = auth.flows.lock().unwrap();
    if signing_out.contains(&group) {
        return Err("Claude Code sign-out is in progress.");
    }
    if let Some((id, flow)) = flows
        .iter()
        .find(|(_, flow)| flow.group == group && flow.control.is_some())
    {
        return if id == &instance.id && flow.owner == owner && flow.state["phase"] != "cancelled" {
            Ok(flow.state.clone())
        } else {
            Err("Claude Code sign-in is already in progress.")
        };
    }
    let id = uuid::Uuid::new_v4().to_string();
    let (control, controls) = mpsc::unbounded_channel();
    let mut initial = idle(&instance.id);
    initial["phase"] = json!("starting");
    initial["flowId"] = json!(id);
    initial["expiresAt"] = json!(iso(now_ms() + TIMEOUT.as_millis() as i64));
    flows.insert(
        instance.id.clone(),
        Flow {
            owner: owner.to_owned(),
            group,
            state: initial.clone(),
            control: Some(control),
        },
    );
    let _ = auth.changes.send(instance.id.clone());
    let state = state.clone();
    let server_callback = payload["callbackMode"] == "server";
    tokio::spawn(async move {
        let result = login(&state, &instance, &id, &method, server_callback, controls).await;
        state.claude.auth.finish(&instance.id, &id, result);
        super::status::refresh(&state, &Value::Null).await;
    });
    Ok(initial)
}

fn control(
    auth: &AuthFlows,
    instance_id: &str,
    owner: &str,
    operation: &str,
    payload: &Value,
) -> Result<Value, &'static str> {
    let mut flows = auth.flows.lock().unwrap();
    let flow_id = string(payload, "flowId").ok_or("A Claude sign-in flow is required.")?;
    let flow = flows
        .get_mut(instance_id)
        .filter(|f| {
            f.owner == owner
                && f.state["flowId"] == flow_id
                && matches!(
                    f.state["phase"].as_str(),
                    Some("starting" | "waiting" | "verifying")
                )
        })
        .ok_or("This sign-in interaction is no longer available.")?;
    let control = flow
        .control
        .as_ref()
        .ok_or("This sign-in interaction is no longer available.")?;
    match operation {
        "cancel" => {
            control
                .send(Input::Cancel)
                .map_err(|_| "This sign-in interaction is no longer available.")?;
            settle(&mut flow.state, "cancelled", "Sign-in cancelled.");
        }
        "complete" => {
            if flow.state["phase"] != "waiting"
                || flow.state["interaction"]["acceptsCallback"] != true
            {
                return Err("This sign-in does not accept a code.");
            }
            control
                .send(Input::Code(code(payload)?))
                .map_err(|_| "This sign-in interaction is no longer available.")?;
            flow.state["phase"] = json!("verifying");
            flow.state["authorizationUrl"] = Value::Null;
            flow.state["interaction"] = Value::Null;
        }
        _ => return Err("This sign-in interaction does not accept a response."),
    }
    let _ = auth.changes.send(instance_id.to_owned());
    Ok(flow.state.clone())
}

async fn logout(
    state: &Arc<AppState>,
    instance: &Instance,
    owner: &str,
) -> Result<Value, &'static str> {
    let auth = &state.claude.auth;
    let group = instance.group();
    let controls = {
        let mut signing_out = auth.logging_out.lock().unwrap();
        if !signing_out.insert(group.clone()) {
            return Err("Claude Code sign-out is already in progress.");
        }
        let mut flows = auth.flows.lock().unwrap();
        let controls = flows
            .values_mut()
            .filter(|flow| flow.group == group)
            .filter_map(|flow| {
                let control = flow.control.clone()?;
                let _ = control.send(Input::Cancel);
                settle(&mut flow.state, "cancelled", "Sign-in cancelled.");
                let _ = auth
                    .changes
                    .send(flow.state["instanceId"].as_str().unwrap_or_default().into());
                Some(control)
            })
            .collect::<Vec<_>>();
        controls
    };
    for control in controls {
        control.closed().await;
    }
    super::turn::stop_group(state, &group).await;
    let result = instance.output(&["auth", "logout"]).await;
    let mut snapshot = idle(&instance.id);
    let success = matches!(result, Ok((true, _)));
    snapshot["message"] = json!(if success {
        "Signed out of Claude Code."
    } else {
        "Could not sign out of Claude Code."
    });
    auth.flows.lock().unwrap().insert(
        instance.id.clone(),
        Flow {
            owner: owner.into(),
            group: group.clone(),
            state: snapshot.clone(),
            control: None,
        },
    );
    auth.logging_out.lock().unwrap().remove(&group);
    let _ = auth.changes.send(instance.id.clone());
    super::status::refresh(state, &Value::Null).await;
    if success {
        Ok(snapshot)
    } else {
        Err("Could not sign out of Claude Code.")
    }
}

pub(crate) fn rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    id: ReqId,
    owner: &str,
    operation: &str,
    payload: Value,
) -> Option<tokio::task::JoinHandle<()>> {
    let instance_id = string(&payload, "instanceId").unwrap_or("unknown");
    let err = |detail| json!({"_tag":"ProviderSetupError","instanceId":instance_id,"operation":operation,"detail":detail});
    let Some(instance) = Instance::from_settings(&state.settings.current(), instance_id) else {
        let _ = tx.send(failure(
            &id,
            err("This provider has no Rust sign-in controller."),
        ));
        return None;
    };
    if operation == "subscribe" {
        let mut changes = state.claude.auth.changes.subscribe();
        let (state, tx, owner) = (state.clone(), tx.clone(), owner.to_owned());
        return Some(tokio::spawn(async move {
            let mut last = Value::Null;
            loop {
                let snapshot = state.claude.auth.snapshot(&instance.id, &owner);
                if snapshot != last {
                    if tx.send(chunk(&id, vec![snapshot.clone()])).is_err() {
                        break;
                    }
                    last = snapshot;
                }
                match changes.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }));
    }
    if operation == "logout" {
        let (state, tx, owner) = (state.clone(), tx.clone(), owner.to_owned());
        tokio::spawn(async move {
            let result = logout(&state, &instance, &owner).await;
            let out = match result {
                Ok(snapshot) => success(&id, snapshot),
                Err(detail) => failure(
                    &id,
                    json!({"_tag":"ProviderSetupError","instanceId":instance.id,"operation":"logout","detail":detail}),
                ),
            };
            let _ = tx.send(out);
        });
        return None;
    }
    let result = match operation {
        "start" if instance.enabled => start(state, instance, owner, &payload),
        "start" => Err("Claude is disabled in T3 Code settings."),
        "complete" | "cancel" | "respond" => {
            control(&state.claude.auth, &instance.id, owner, operation, &payload)
        }
        "removeMethod" => Err("Claude Code manages its sign-in methods."),
        _ => Err("Unknown Claude sign-in operation."),
    };
    let _ = tx.send(match result {
        Ok(value) => success(&id, value),
        Err(detail) => failure(&id, err(detail)),
    });
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_flow_owner_can_submit_a_code_once() {
        let auth = AuthFlows::new();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut state = idle("claudeAgent");
        state["phase"] = json!("waiting");
        state["flowId"] = json!("test-flow");
        state["interaction"] = json!({"acceptsCallback":true});
        auth.flows.lock().unwrap().insert(
            "claudeAgent".into(),
            Flow {
                owner: "owner".into(),
                group: "group".into(),
                state,
                control: Some(sender),
            },
        );
        let input = json!({"flowId":"test-flow","callbackUrl":"fixture"});
        assert_eq!(auth.snapshot("claudeAgent", "other")["phase"], "idle");
        assert!(control(&auth, "claudeAgent", "other", "complete", &input).is_err());
        assert!(receiver.try_recv().is_err());
        let next = control(&auth, "claudeAgent", "owner", "complete", &input).unwrap();
        assert_eq!(next["phase"], "verifying");
        assert!(matches!(receiver.try_recv(),Ok(Input::Code(code)) if code == "fixture"));
        assert!(control(&auth, "claudeAgent", "owner", "complete", &input).is_err());
        let cancelled = control(&auth, "claudeAgent", "owner", "cancel", &input).unwrap();
        assert_eq!(cancelled["phase"], "cancelled");
        assert!(matches!(receiver.try_recv(), Ok(Input::Cancel)));
    }

    #[test]
    fn only_vendor_https_links_reach_the_client() {
        for url in [
            "https://claude.ai/oauth",
            "https://console.anthropic.com/oauth",
            "https://claude.com/sso",
        ] {
            assert_eq!(sign_in_url(url), Some(url));
        }
        for url in [
            "http://claude.ai/",
            "https://claude.ai.example.org/",
            "https://example.org/claude.ai",
            "https://person@claude.ai/",
            "https://claude.ai/\nhttps://claude.ai/",
        ] {
            assert!(sign_in_url(url).is_none());
        }
        assert!(code(&json!({"callbackUrl":"one\ntwo"})).is_err());
    }
}
