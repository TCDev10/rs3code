//! One actor per Codex thread serializes input, projection writes and native frames.
#[path = "codex_events.rs"]
mod events;
#[path = "codex_input.rs"]
mod input;
#[path = "codex_wire.rs"]
pub(crate) mod wire;

#[path = "codex_preparation.rs"]
pub(crate) mod preparation;

use crate::codex_catalog;
use crate::codex_projection::{self as projection, Turn};
use crate::codex_store::{field, persist, receipt, write, Record};
use crate::state::AppState;
use crate::threads::{now, publish_shell, publish_thread, thread_cwd};
use events::RuntimeRequest;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep_until, Instant};
use wire::{Wire, REQUEST_TIMEOUT};

const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
const STREAM_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Default)]
pub(crate) struct Sessions {
    actors: Mutex<HashMap<String, mpsc::UnboundedSender<Command>>>,
    pub(crate) catalog: codex_catalog::Catalog,
    #[cfg(test)]
    test_wires: Mutex<std::collections::VecDeque<Wire>>,
}

struct Command {
    body: Value,
    reply: oneshot::Sender<Result<i64, String>>,
}

impl Sessions {
    pub fn retire(&self, thread: &str) {
        if let Some(actor) = self.actors.lock().unwrap().remove(thread) {
            let _ = actor.send(Command {
                body: json!({"type":"retire"}),
                reply: oneshot::channel().0,
            });
        }
    }

    fn send(
        &self,
        state: &Arc<AppState>,
        thread: &str,
        body: Value,
    ) -> oneshot::Receiver<Result<i64, String>> {
        let (reply, result) = oneshot::channel();
        let mut actors = self.actors.lock().unwrap();
        let actor = actors.entry(thread.into()).or_insert_with(|| {
            let (send, receive) = mpsc::unbounded_channel();
            tokio::spawn(Actor::run(state.clone(), thread.to_owned(), receive));
            send
        });
        if let Err(failed) = actor.send(Command { body, reply }) {
            let (send, receive) = mpsc::unbounded_channel();
            let _ = send.send(failed.0);
            *actor = send;
            tokio::spawn(Actor::run(state.clone(), thread.to_owned(), receive));
        }
        result
    }
}

pub(crate) fn handles(kind: &str) -> bool {
    matches!(
        kind,
        "message.dispatch"
            | "thread.stop"
            | "run.interrupt"
            | "runtime-request.respond"
            | "thread.user-input.dismiss"
            | "queued-run.cancel"
            | "queued-run.edit"
            | "queued-run.reorder"
            | "queued-run.start"
            | "prepared-run.progress"
            | "prepared-run.release"
            | "prepared-run.fail"
            | "prepared-run.retry"
            | "queue.resume"
            | "queued-message.promote-to-steer"
            | "thread.runtime-mode.set"
            | "thread.interaction-mode.set"
            | "thread.model-selection.set"
    )
}

pub(crate) fn is_codex(state: &AppState, instance: &str) -> bool {
    let settings = state.settings.current();
    let config = &settings["providerInstances"][instance];
    config["enabled"] != false
        && (config["driver"] == "codex" || (config.is_null() && instance == "codex"))
}

pub(crate) async fn dispatch(state: &Arc<AppState>, command: &Value) -> Result<i64, String> {
    let thread_id = command["threadId"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("threadId is required")?;
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or("Thread is missing")?;
    if !is_codex(state, field(&thread, "providerInstanceId")) {
        return Err("This thread has no enabled Codex provider".into());
    }
    state
        .codex
        .send(state, thread_id, command.clone())
        .await
        .map_err(|_| "Codex session closed")?
}

pub(crate) async fn force_stop(state: &Arc<AppState>, input: &Value) -> Result<Value, String> {
    let mut command = input.clone();
    command["type"] = json!("force-stop");
    dispatch(state, &command).await?;
    Ok(json!({"outcome":"released","sharedWithThreadIds":[]}))
}

struct Live {
    wire: Wire,
    session: Value,
    native: Option<String>,
    model: Option<String>,
}

struct Steering {
    command: Command,
    method_id: u64,
    deadline: Instant,
    promoted_run: Option<Value>,
}

struct Actor {
    state: Arc<AppState>,
    thread: String,
    live: Option<Live>,
    turn: Option<Turn>,
    installation_use: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    inbox: mpsc::UnboundedReceiver<Command>,
    pending: HashMap<String, RuntimeRequest>,
    steer: Option<Steering>,
    stopping: Option<(u64, Instant)>,
    stream_flush: Option<Instant>,
    retired: bool,
}

impl Actor {
    async fn run(state: Arc<AppState>, thread: String, inbox: mpsc::UnboundedReceiver<Command>) {
        let mut actor = Self {
            state,
            thread,
            live: None,
            turn: None,
            installation_use: None,
            inbox,
            pending: HashMap::new(),
            steer: None,
            stopping: None,
            stream_flush: None,
            retired: false,
        };
        let mut idle = Instant::now() + IDLE_TIMEOUT;
        while !actor.retired {
            if actor.stream_flush.is_some_and(|at| at <= Instant::now()) {
                actor.stream_flush = None;
                actor.publish_current();
            }

            if let Ok(cmd) = actor.inbox.try_recv() {
                actor.command(cmd).await;
            } else if let Some(frame) = actor
                .live
                .as_mut()
                .and_then(|live| live.wire.buffered.pop_front())
            {
                actor.frame(frame).await;
            } else if let Some(run) = actor.next_run() {
                actor.start(run).await;
            } else {
                let deadline = actor
                    .stopping
                    .map(|(_, ts)| ts)
                    .into_iter()
                    .chain(actor.steer.as_ref().map(|steer| steer.deadline))
                    .chain(actor.stream_flush)
                    .chain(actor.turn.is_none().then_some(idle))
                    .min();
                tokio::select! {
                    command = actor.inbox.recv() => {
                        let Some(command) = command else { break; };
                        actor.command(command).await;
                    }
                    frame = receive(&mut actor.live), if actor.live.is_some() => {
                        match frame {
                            Ok(frame) => actor.frame(frame).await,
                            Err(_) => {
                                let status = if actor.stopping.is_some() {"interrupted"} else {"failed"};
                                actor.lose_provider(status).await;
                            }
                        }
                    }
                    _ = wait(deadline) => {
                        if actor.stopping.is_some_and(|(_,at)|at<=Instant::now()) {
                            actor.lose_provider("interrupted").await;
                        } else if actor.steer.as_ref().is_some_and(|s|s.deadline<=Instant::now()) {
                            // Delivery is unknown. A retired session cannot accept a duplicate steer.
                            actor.lose_provider("failed").await;
                        } else if actor.stream_flush.take().is_some() {
                            actor.publish_current();
                        } else {
                            let mut actors = actor.state.codex.actors.lock().unwrap();
                            if actor.inbox.is_empty() {
                                actor.inbox.close();
                                actors.remove(&actor.thread);
                                break;
                            }
                        }
                    }
                }
            }
            idle = Instant::now() + IDLE_TIMEOUT;
        }
        actor.lose_provider("interrupted").await;
    }

    fn next_run(&self) -> Option<Value> {
        if self.turn.is_some()
            || preparation::preparing(&self.state.db, &self.thread)
                .ok()?
                .is_some()
        {
            return None;
        }
        projection::queued(&self.state.db, &self.thread)
            .ok()?
            .into_iter()
            .find(|run| run["queueHeld"] != true)
    }

    fn publish(&self, sequence: i64) {
        publish_shell(&self.state, &self.thread, sequence);
        publish_thread(&self.state, &self.thread);
    }

    fn publish_current(&self) {
        self.publish(self.state.db.max_sequence());
    }

    async fn start(&mut self, mut run: Value) {
        if projection::update_run(&self.state.db, &mut run, "starting", None).is_err() {
            self.retired = true;
            return;
        }
        if let Some(run_id) = run["id"].as_str() {
            let _ =
                crate::orchestration_checkpoints::capture(&self.state, &self.thread, run_id, true);
        }
        self.publish_current();
        let state = self.state.clone();
        let thread_id = self.thread.clone();
        let mut live = self.live.take();
        let mut pending_commands = Vec::new();
        let mut accepting = true;
        let result = {
            let start = async {
                let gate = state.providers.updates.gate("codex");
                let installation_use = gate.read_owned().await;
                let turn = Self::start_native(&state, &thread_id, &mut live, &run).await?;
                Ok::<_, String>((turn, installation_use))
            };
            tokio::pin!(start);
            loop {
                tokio::select! {
                    result=&mut start=>break result,
                    command=self.inbox.recv(), if accepting => {
                        let Some(command)=command else {
                            accepting=false;
                            continue;
                        };
                        let body=&command.body;
                        // Starting a native turn can wait on plugins. Queued
                        // input can commit before Codex gives the turn its ID.
                        let can_queue=field(body,"type")=="message.dispatch"
                            && pending_commands.is_empty()
                            && (matches!(body["dispatchMode"]["type"].as_str(),None|Some("start_immediately"|"queue_after_active"))
                                || body["deliveryIntent"].is_string());
                        if can_queue {
                            self.command(command).await;
                        } else {
                            pending_commands.push(command);
                        }
                    }
                }
            }
        };
        self.live = live;
        match result {
            Ok((turn, installation_use)) => {
                self.installation_use = Some(installation_use);
                self.turn = Some(turn);
                self.session_status("running");
                self.publish_current();
            }
            Err(_) => {
                let interrupted =
                    pending_commands
                        .iter()
                        .any(|cmd| match field(&cmd.body, "type") {
                            "thread.stop" | "force-stop" => {
                                cmd.body["runId"].is_null() || cmd.body["runId"] == run["id"]
                            }
                            "run.interrupt" => cmd.body["runId"] == run["id"],
                            _ => false,
                        });
                let status = if interrupted { "interrupted" } else { "failed" };
                if let Ok(sequence) = projection::update_run(&self.state.db, &mut run, status, None)
                {
                    self.publish(sequence);
                }
                self.lose_provider(status).await;
                let _ = self.set_hold(true, None);
                self.publish_current();
            }
        }
        for command in pending_commands {
            self.command(command).await;
        }
    }

    async fn start_native(
        state: &AppState,
        thread_id: &str,
        slot: &mut Option<Live>,
        run: &Value,
    ) -> Result<Turn, String> {
        let thread = state
            .db
            .thread_payload(thread_id)
            .ok_or("Thread is missing")?;
        let instance = field(run, "providerInstanceId");
        let cwd = thread_cwd(state, &thread);
        let path = Path::new(&cwd);
        if !path.is_dir() {
            if !path.starts_with(state.t3_home.join("scratch")) {
                return Err("Codex workspace is unavailable".into());
            }
            std::fs::create_dir_all(path).map_err(|_| "Cannot create Codex scratch workspace")?;
        }
        let message = projection::user_message(&state.db, field(run, "userMessageId"))?;
        let prompt = input::turn_input(&state.t3_home, thread_id, &message)?;
        let fresh = run["freshContext"] == true;
        if slot.as_ref().is_some_and(|live| {
            live.session["providerInstanceId"] != instance || live.session["cwd"] != cwd
        }) {
            if let Some(mut live) = slot.take() {
                live.wire.stop().await;
                Self::persist_session(state, thread_id, &mut live, "stopped");
            }
        }
        if slot.is_none() {
            #[cfg(test)]
            let scripted = state.codex.test_wires.lock().unwrap().pop_front();
            #[cfg(not(test))]
            let scripted: Option<Wire> = None;
            let mut wire = match scripted {
                Some(wire) => wire,
                None => Wire::spawn(state, instance, path)?,
            };
            wire.initialize().await?;
            let timestamp = now();
            let session = json!({"id":format!("rs3-codex-session:{}",uuid::Uuid::new_v4()),
                "driver":"codex","providerInstanceId":instance,"status":"ready","cwd":cwd,
                "model":input::model(&run["modelSelection"]),"capabilities":capabilities(),
                "extensionStatuses":[],"createdAt":timestamp,"updatedAt":timestamp,"lastError":null});
            *slot = Some(Live {
                wire,
                session,
                native: None,
                model: None,
            });
            Self::persist_session(state, thread_id, slot.as_mut().unwrap(), "ready");
        }
        let live = slot.as_mut().unwrap();
        if live.native.is_none() || fresh {
            let saved = (!fresh)
                .then(|| projection::saved_native(&state.db, thread_id, instance))
                .flatten();
            let method = if saved.is_some() {
                "thread/resume"
            } else {
                "thread/start"
            };
            let params = input::load_params(&thread, run, &cwd, saved.as_deref());
            let response = live.wire.call(method, params).await?;
            live.native = Some(
                response["thread"]["id"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .ok_or("Codex thread id is missing")?
                    .into(),
            );
            live.model = response["model"]
                .as_str()
                .or_else(|| response["thread"]["model"].as_str())
                .map(str::to_owned);
        }
        let native = live.native.as_deref().unwrap();
        let mut params = input::turn_params(&thread, run, &cwd, native, prompt);
        if !params["collaborationMode"].is_object() {
            if let Some(model) = &live.model {
                params["collaborationMode"] = json!({
                    "mode":if thread["interactionMode"]=="plan" {"plan"} else {"default"},
                    "settings":{"model":model}
                });
                if let Some(effort) = params.get("effort").cloned() {
                    params["collaborationMode"]["settings"]["reasoning_effort"] = effort;
                }
            } else if thread["interactionMode"] == "plan" {
                return Err("Codex did not report its default model for planning".into());
            }
        }
        let reply = live.wire.call("turn/start", params).await?;
        let turn = reply["turn"]["id"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or("Codex turn id is missing")?;
        Turn::open(
            &state.db,
            run.clone(),
            native,
            turn,
            field(&live.session, "id"),
        )
    }

    fn session_status(&mut self, status: &str) {
        if let Some(live) = &mut self.live {
            Self::persist_session(&self.state, &self.thread, live, status);
        }
    }

    fn persist_session(state: &AppState, thread: &str, live: &mut Live, status: &str) {
        let _ = write(&state.db, thread, None, |conn, ts, seq| {
            live.session["status"] = json!(status);
            live.session["updatedAt"] = json!(ts);
            persist(
                conn,
                thread,
                Record::Session,
                &mut live.session,
                ts,
                "",
                seq,
            )
        });
    }

    async fn lose_provider(&mut self, status: &str) {
        if let Some(live) = &mut self.live {
            live.wire.stop().await;
        }
        if status == "failed" {
            if let Some(turn) = &mut self.turn {
                let _=turn.item(&self.state.db,"transport","error",json!({"failure":{
                    "class":"transport_error","message":"The Codex app-server connection closed",
                    "code":"codex_connection_closed","retryable":true
                }}),"failed",None);
            }
        }
        self.finish_turn(status);
        if self.live.is_some() {
            self.session_status("stopped");
            self.live = None;
            self.publish_current();
        }
    }

    fn finish_turn(&mut self, status: &str) {
        if let Some(steer) = self.steer.take() {
            let _ = steer.command.reply.send(Err(
                "Codex ended the target turn before acknowledging steering".into(),
            ));
        }
        self.pending.clear();
        self.stopping = None;
        self.stream_flush = None;
        let _installation_use = self.installation_use.take();
        if let Some(turn) = self.turn.take() {
            let run_id = turn.run["id"].as_str().map(str::to_owned);
            if status == "failed" {
                let _ = self.set_hold(true, None);
            }
            if let Some(run_id) = run_id.as_deref() {
                let _ = crate::orchestration_checkpoints::capture(
                    &self.state,
                    &self.thread,
                    run_id,
                    false,
                );
            }
            let _ = turn.finish(&self.state.db, status);
            self.session_status("ready");
            self.publish_current();
            if status == "completed" {
                if let Some(run_id) = run_id {
                    crate::prompt_suggestions::sample_after_completed_turn(
                        self.state.clone(),
                        self.thread.clone(),
                        run_id,
                    );
                }
            }
        }
    }

    fn queue_held(&self) -> bool {
        self.state
            .db
            .thread_payload(&self.thread)
            .is_some_and(|thread| thread["_codexQueueHeld"] == true)
    }

    fn set_hold(&self, held: bool, cmd: Option<&Value>) -> Result<i64, String> {
        let mut queued = projection::queued(&self.state.db, &self.thread)?;
        write(&self.state.db, &self.thread, cmd, |conn, ts, seq| {
            conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$._codexQueueHeld',json(?2)) WHERE thread_id=?1",
                params![self.thread,if held {"true"} else {"false"}])?;
            for run in &mut queued {
                run["queueHeld"] = json!(held);
                persist(
                    conn,
                    &self.thread,
                    Record::Run,
                    run,
                    ts,
                    cmd.map(|c| field(c, "commandId")).unwrap_or(""),
                    seq,
                )?;
            }
            Ok(())
        })
    }

    async fn command(&mut self, mut cmd: Command) {
        match receipt(&self.state.db, &self.thread, &cmd.body) {
            Ok(Some(sequence)) => {
                let _ = cmd.reply.send(Ok(sequence));
                return;
            }
            Err(error) => {
                let _ = cmd.reply.send(Err(error));
                return;
            }
            Ok(None) => {}
        }
        let kind = field(&cmd.body, "type").to_owned();
        if kind == "message.dispatch" {
            let projection = self.state.db.thread_projection(&self.thread);
            cmd.body["dispatchMode"] = input::resolve_dispatch_mode(
                &cmd.body,
                projection.as_ref(),
                self.turn.as_ref().and_then(|turn| turn.run["id"].as_str()),
                self.stopping.is_some(),
            );
        }
        let result = match kind.as_str() {
            "message.dispatch" | "queued-message.promote-to-steer" => {
                let mode = cmd.body["dispatchMode"]["type"]
                    .as_str()
                    .unwrap_or("start_immediately");
                let promote = kind == "queued-message.promote-to-steer";
                if promote || mode == "steer_active" {
                    if let Err((cmd, error)) = self.steer(cmd, promote).await {
                        let _ = cmd.reply.send(Err(error));
                    }
                    return;
                }
                let restart = mode == "restart_active";
                let deferred = mode == "defer_start";
                if field(&cmd.body, "messageId").is_empty() {
                    cmd.body["messageId"] = json!(uuid::Uuid::new_v4().to_string());
                }
                if restart {
                    self.restart(&mut cmd.body).await
                } else if deferred
                    && (self.turn.is_some()
                        || preparation::preparing(&self.state.db, &self.thread)
                            .is_ok_and(|run| run.is_some()))
                {
                    Err("A Codex run is already active".into())
                } else {
                    self.enqueue(&mut cmd.body)
                }
            }
            "runtime-request.respond" | "thread.user-input.dismiss" => {
                self.respond(&cmd.body).await
            }
            "thread.stop" | "run.interrupt" => self.interrupt(&cmd.body).await,
            "queued-run.cancel" | "queued-run.edit" | "queued-run.reorder" | "queued-run.start" => {
                self.change_queue(&cmd.body)
            }
            "prepared-run.retry" if self.turn.is_some() => {
                Err("A Codex run is already active".into())
            }
            "prepared-run.progress"
            | "prepared-run.release"
            | "prepared-run.fail"
            | "prepared-run.retry" => preparation::transition(
                &self.state.db,
                &self.thread,
                &cmd.body,
                field(&cmd.body, "runId"),
            ),
            "queue.resume" => self.set_hold(false, Some(&cmd.body)),
            "thread.runtime-mode.set" | "thread.interaction-mode.set" => {
                self.change_defaults(&cmd.body)
            }
            "thread.model-selection.set" => {
                let updated = self.change_defaults(&cmd.body);
                if updated.is_ok() {
                    self.apply_live_model_selection(&cmd.body["modelSelection"])
                        .await;
                }
                updated
            }
            "force-stop" => {
                let run_id = field(&cmd.body, "runId");
                let target = self
                    .turn
                    .as_ref()
                    .map(|t| t.run.clone())
                    .or_else(|| projection::latest_started(&self.state.db, &self.thread));
                if !run_id.is_empty() && target.is_none_or(|run| run["id"] != run_id) {
                    Err("Codex run was superseded".into())
                } else {
                    let result = self.set_hold(true, Some(&cmd.body));
                    if result.is_ok() {
                        self.lose_provider("interrupted").await;
                    }
                    result
                }
            }
            "retire" => {
                self.retired = true;
                Ok(self.state.db.max_sequence())
            }
            _ => Err("Unknown Codex command".into()),
        };
        if let Ok(sequence) = result {
            self.publish(sequence);
        }
        let _ = cmd.reply.send(result);
    }

    fn enqueue(&self, cmd: &mut Value) -> Result<i64, String> {
        let thread = self
            .state
            .db
            .thread_payload(&self.thread)
            .ok_or("Thread is missing")?;
        if cmd
            .get("modelSelection")
            .is_some_and(|selection| selection["instanceId"] != thread["providerInstanceId"])
        {
            return Err(
                "Switch the thread's provider before dispatching to a different Codex instance"
                    .into(),
            );
        }
        projection::check_message_id(&self.state.db, field(cmd, "messageId"))?;
        input::claim_attachments(&self.state.t3_home, &self.thread, cmd)?;
        if self.queue_held()
            && cmd["scheduledTaskId"].is_null()
            && matches!(cmd["createdBy"].as_str(), None | Some("user"))
            && matches!(
                cmd["creationSource"].as_str(),
                None | Some("web" | "mobile")
            )
        {
            self.set_hold(false, None)?;
        }
        projection::enqueue(&self.state.db, &thread, cmd)
    }

    async fn restart(&mut self, cmd: &mut Value) -> Result<i64, String> {
        let target = cmd["dispatchMode"]["targetRunId"].clone();
        if self
            .turn
            .as_ref()
            .is_none_or(|turn| turn.run["id"] != target)
            || self.stopping.is_some()
        {
            return Err("Codex restart targets an earlier run".into());
        }
        let sequence = self.enqueue(cmd)?;
        self.interrupt(&json!({"type":"run.interrupt","runId":target,"threadId":self.thread}))
            .await?;
        Ok(sequence)
    }

    fn change_defaults(&self, cmd: &Value) -> Result<i64, String> {
        let mut thread = self
            .state
            .db
            .thread_payload(&self.thread)
            .ok_or("Thread is missing")?;
        let (key, column, event) = match field(cmd, "type") {
            "thread.runtime-mode.set"
                if matches!(
                    field(cmd, "runtimeMode"),
                    "approval-required" | "auto-accept-edits" | "auto" | "full-access"
                ) =>
            {
                (
                    "runtimeMode",
                    Some("runtime_mode"),
                    "thread.runtime-mode-updated",
                )
            }
            "thread.interaction-mode.set"
                if matches!(field(cmd, "interactionMode"), "default" | "plan") =>
            {
                (
                    "interactionMode",
                    Some("interaction_mode"),
                    "thread.interaction-mode-updated",
                )
            }
            "thread.model-selection.set"
                if cmd["modelSelection"]["instanceId"] == thread["providerInstanceId"]
                    && cmd["modelSelection"]["model"].is_string() =>
            {
                ("modelSelection", None, "thread.model-selection-updated")
            }
            _ => return Err("Invalid Codex thread mode or model".into()),
        };
        thread[key] = cmd[key].clone();
        write(&self.state.db, &self.thread, Some(cmd), |conn, ts, seq| {
            thread["updatedAt"] = json!(ts);
            conn.execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json=?2 WHERE thread_id=?1",
                params![self.thread, thread.to_string()],
            )?;
            if let Some(column) = column {
                conn.execute(&format!("UPDATE orchestration_v2_projection_threads SET {column}=?2 WHERE thread_id=?1"),
                    params![self.thread,field(&thread,key)])?;
            }
            *seq = crate::db::Database::append_thread_event(
                conn,
                &self.thread,
                event,
                field(cmd, "commandId"),
                ts,
                &thread,
            )?;
            Ok(())
        })
    }

    async fn apply_live_model_selection(&mut self, model_selection: &Value) {
        if self.turn.is_none() {
            return;
        }
        let Some(service_tier) = input::service_tier(model_selection) else {
            return;
        };
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let Some(native) = live.native.clone() else {
            return;
        };
        if let Err(error) = live
            .wire
            .call(
                "thread/settings/update",
                json!({"threadId": native, "serviceTier": service_tier}),
            )
            .await
        {
            eprintln!("orchestration-v2.codex-service-tier-update-failed: {error}");
        }
    }

    async fn steer(&mut self, mut cmd: Command, promote: bool) -> Result<(), (Command, String)> {
        let result = async {
            let turn = self.turn.as_ref().ok_or("Codex turn is no longer active")?;
            if self.stopping.is_some() || self.steer.is_some() {
                return Err("Codex is already changing this turn".into());
            }
            let target = if promote {
                &cmd.body["targetRunId"]
            } else {
                &cmd.body["dispatchMode"]["targetRunId"]
            };
            if target != &turn.run["id"] {
                return Err("Codex steer targets an earlier run".into());
            }
            let promoted = if promote {
                let queue = projection::queued(&self.state.db, &self.thread)?;
                let run = queue
                    .into_iter()
                    .find(|r| r["id"] == cmd.body["queuedRunId"])
                    .ok_or("Queued Codex run is missing")?;
                let message =
                    projection::user_message(&self.state.db, field(&run, "userMessageId"))?;
                for field in [
                    "messageId",
                    "text",
                    "attachments",
                    "createdBy",
                    "creationSource",
                ] {
                    cmd.body[field] = if field == "messageId" {
                        message["id"].clone()
                    } else {
                        message[field].clone()
                    };
                }
                Some(run)
            } else {
                None
            };
            if field(&cmd.body, "messageId").is_empty() {
                cmd.body["messageId"] = json!(uuid::Uuid::new_v4().to_string());
            }
            if !promote {
                projection::check_message_id(&self.state.db, field(&cmd.body, "messageId"))?;
            }
            input::claim_attachments(&self.state.t3_home, &self.thread, &mut cmd.body)?;
            let prompt = input::turn_input(&self.state.t3_home, &self.thread, &cmd.body)?;
            let live = self.live.as_mut().unwrap();
            let id = live
                .wire
                .request(
                    "turn/steer",
                    json!({"threadId":live.native,"expectedTurnId":turn.native,
                "clientUserMessageId":cmd.body["messageId"],"input":prompt}),
                )
                .await?;
            Ok((id, promoted))
        }
        .await;
        match result {
            Ok((method_id, promoted_run)) => {
                self.steer = Some(Steering {
                    command: cmd,
                    method_id,
                    deadline: Instant::now() + REQUEST_TIMEOUT,
                    promoted_run,
                });
                Ok(())
            }
            Err(error) => Err((cmd, error)),
        }
    }

    fn change_queue(&self, cmd: &Value) -> Result<i64, String> {
        let mut queue = projection::queued(&self.state.db, &self.thread)?;
        let index = queue
            .iter()
            .position(|run| run["id"] == cmd["runId"])
            .ok_or("Queued Codex run is missing")?;
        let mut target = queue.remove(index);
        let db = &self.state.db;
        match field(cmd, "type") {
            "queued-run.cancel" => projection::update_run(db, &mut target, "cancelled", Some(cmd)),
            "queued-run.edit" => {
                let mut message = projection::user_message(db, field(&target, "userMessageId"))?;
                message["messageId"] = message["id"].clone();
                message["commandId"] = cmd["commandId"].clone();
                message["text"] = cmd["text"].clone();
                if let Some(attachments) = cmd.get("attachments") {
                    message["attachments"] = attachments.clone();
                }
                if let Some(selection) = cmd.get("modelSelection") {
                    if selection["instanceId"] != target["providerInstanceId"] {
                        return Err("Queued Codex model belongs to a different provider".into());
                    }
                    target["modelSelection"] = selection.clone();
                }
                input::claim_attachments(&self.state.t3_home, &self.thread, &mut message)?;
                write(db, &self.thread, Some(cmd), |conn, ts, seq| {
                    projection::record_input(conn, &target, &message, "turn_start", ts, seq)?;
                    persist(
                        conn,
                        &self.thread,
                        Record::Run,
                        &mut target,
                        ts,
                        field(cmd, "commandId"),
                        seq,
                    )
                })
            }
            _ => {
                let start = cmd["type"] == "queued-run.start";
                if start && self.turn.is_some() {
                    return Err("A Codex turn is already running".into());
                }
                let index = if start {
                    0
                } else if cmd["beforeRunId"].is_null() {
                    queue.len()
                } else {
                    queue
                        .iter()
                        .position(|run| run["id"] == cmd["beforeRunId"])
                        .ok_or("Queue destination is missing")?
                };
                queue.insert(index, target);
                write(db, &self.thread, Some(cmd), |conn, ts, seq| {
                    if start {
                        conn.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$._codexQueueHeld',json('false')) WHERE thread_id=?1",[&self.thread])?;
                    }
                    for (i, run) in queue.iter_mut().enumerate() {
                        if start {
                            run["queueHeld"] = json!(false);
                        }
                        run["queuePosition"] = json!(i + 1);
                        persist(
                            conn,
                            &self.thread,
                            Record::Run,
                            run,
                            ts,
                            field(cmd, "commandId"),
                            seq,
                        )?;
                    }
                    Ok(())
                })
            }
        }
    }

    async fn interrupt(&mut self, cmd: &Value) -> Result<i64, String> {
        if self.turn.is_none() {
            if let Some(run) = preparation::preparing(&self.state.db, &self.thread)? {
                let run_id = field(&run, "id");
                if cmd["type"] == "thread.stop" || cmd["runId"] == run_id {
                    self.set_hold(true, None)?;
                    return preparation::transition(&self.state.db, &self.thread, cmd, run_id);
                }
            }
        }
        let hold = cmd["type"] == "thread.stop" || cmd["holdQueue"] == true;
        if let Some(turn) = &self.turn {
            if cmd["type"] == "run.interrupt" && turn.run["id"] != cmd["runId"] {
                return Err("Codex interrupt targets an earlier run".into());
            }
        } else if cmd["type"] == "run.interrupt" {
            return Err("Codex turn is no longer active".into());
        }
        let sequence = if hold {
            self.set_hold(true, Some(cmd))?
        } else {
            write(&self.state.db, &self.thread, Some(cmd), |_, _, _| Ok(()))?
        };
        if let (Some(turn), Some(live), None) = (&self.turn, &mut self.live, self.stopping) {
            let params = json!({"threadId":live.native,"turnId":turn.native});
            match live.wire.request("turn/interrupt", params).await {
                Ok(id) => self.stopping = Some((id, Instant::now() + STOP_TIMEOUT)),
                Err(_) => self.lose_provider("interrupted").await,
            }
        }
        Ok(sequence)
    }

    async fn respond(&mut self, cmd: &Value) -> Result<i64, String> {
        let id = field(cmd, "requestId");
        let request = self
            .pending
            .get(id)
            .ok_or("Codex runtime request is no longer pending")?;
        let (response, mut saved) = request.response(cmd)?;
        if let Some(attachments) = saved["attachmentsByQuestionId"].as_object_mut() {
            for value in attachments.values_mut() {
                let mut answer = json!({"attachments":value});
                input::claim_attachments(&self.state.t3_home, &self.thread, &mut answer)?;
                *value = answer["attachments"].clone();
            }
        }

        let Some(live) = &mut self.live else {
            return Err("Codex session is closed".into());
        };
        if let Err(err) = live.wire.send(response).await {
            self.lose_provider("failed").await;
            return Err(err);
        }
        self.pending.remove(id);
        self.turn.as_mut().ok_or("Codex turn is closed")?.resolve(
            &self.state.db,
            id,
            if cmd["type"] == "thread.user-input.dismiss" {
                "cancelled"
            } else {
                "resolved"
            },
            Some(&saved),
        )
    }

    async fn frame(&mut self, frame: Value) {
        let method = field(&frame, "method");
        let params = &frame["params"];
        if method.is_empty() {
            if self.stopping.is_some_and(|(id, _)| frame["id"] == id) {
                if frame.get("error").is_some() {
                    self.lose_provider("interrupted").await;
                }
            } else if self
                .steer
                .as_ref()
                .is_some_and(|s| frame["id"] == s.method_id)
            {
                let steering = self.steer.take().unwrap();
                let result =
                    wire::result(frame, "turn/steer").and_then(|_| self.record_steer(&steering));
                if let Ok(sequence) = result {
                    self.publish(sequence);
                }
                let _ = steering.command.reply.send(result);
            }
            return;
        }
        let live = self.live.as_mut().unwrap();
        if method == "account/rateLimits/updated" {
            if codex_catalog::usage_allowed(&self.state, field(&live.session, "providerInstanceId"))
            {
                self.state.codex.catalog.update_limits(
                    field(&live.session, "providerInstanceId"),
                    &params["rateLimits"],
                );
            }
            return;
        }
        if method == "thread/settings/updated"
            && params["threadId"].as_str() == live.native.as_deref()
        {
            if let Some(model) = params["threadSettings"]["model"].as_str() {
                live.model = Some(model.to_owned());
            }
        }
        let native_thread = live.native.as_deref().unwrap_or("");
        let matches_turn = self.turn.as_ref().is_some_and(|turn| {
            let thread = params
                .get("threadId")
                .or_else(|| params.get("conversationId"))
                .and_then(Value::as_str);
            let native_turn = params["turnId"]
                .as_str()
                .or_else(|| params["turn"]["id"].as_str());
            thread.is_none_or(|id| id == native_thread)
                && native_turn.is_none_or(|id| id == turn.native)
        });
        if method == "thread/tokenUsage/updated" && matches_turn {
            if let Ok(sequence) = self
                .turn
                .as_mut()
                .unwrap()
                .token_usage(&self.state.db, &params["tokenUsage"])
            {
                self.publish(sequence);
            }
            return;
        }
        let child_source = params
            .get("threadId")
            .or_else(|| params.get("conversationId"))
            .and_then(Value::as_str)
            .filter(|id| self.turn.as_ref().is_some_and(|turn| turn.knows_agent(id)));
        let child_frame = child_source.is_some();
        if let Some(turn) = &mut self.turn {
            turn.set_child_source(child_source);
        }
        if frame.get("id").is_some() {
            if matches_turn || child_frame {
                if method == "mcpServer/elicitation/request" && !events::can_approve_mcp(params) {
                    let _ = live
                        .wire
                        .send(json!({"id":frame["id"],"result":{"action":"cancel"}}))
                        .await;
                    return;
                }
                if let Some((request, kind, data)) = RuntimeRequest::from_frame(&frame) {
                    let turn = self.turn.as_mut().unwrap();
                    let id = format!("runtime-request:{}:{}", turn.native, uuid::Uuid::new_v4());
                    let native = params
                        .get("approvalId")
                        .or_else(|| params.get("itemId"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| frame["id"].to_string());
                    if let Ok(sequence) = turn.request(
                        &self.state.db,
                        &id,
                        &native,
                        &kind,
                        field(&live.session, "id"),
                        data,
                    ) {
                        self.pending.insert(id, request);
                        self.publish(sequence);
                        return;
                    }
                }
            }
            let _=live.wire.send(json!({"id":frame["id"],"error":{"code":-32601,"message":"Unsupported Codex server request"}})).await;
            return;
        }
        if !matches_turn && !child_frame {
            return;
        }
        if method == "serverRequest/resolved" {
            if let Some(id) = self
                .pending
                .iter()
                .find(|(_, req)| req.delivered(&params["requestId"]))
                .map(|(id, _)| id.clone())
            {
                self.pending.remove(&id);
                if let Ok(sequence) =
                    self.turn
                        .as_mut()
                        .unwrap()
                        .resolve(&self.state.db, &id, "cancelled", None)
                {
                    self.publish(sequence);
                }
            }
            return;
        }
        if method == "turn/completed" && matches_turn {
            if let Some(items) = params["turn"]["items"].as_array() {
                let turn = self.turn.as_mut().unwrap();
                for item in items {
                    if !turn.has_native_item(field(item, "id")) {
                        let _ = events::event(
                            &self.state.db,
                            turn,
                            "item/completed",
                            &json!({"item":item}),
                        );
                    }
                }
            }

            let status = events::status(field(&params["turn"], "status"));
            let status = if matches!(status, "running" | "pending") {
                "failed"
            } else {
                status
            };
            if status == "failed" {
                self.project_failure(&params["turn"]["error"]);
            }
            self.finish_turn(status);
        } else if method == "error" && params["willRetry"] != true {
            self.project_failure(params);
        } else if events::event(&self.state.db, self.turn.as_mut().unwrap(), method, params)
            .unwrap_or(false)
        {
            if method.ends_with("Delta") || method.ends_with("/delta") {
                self.stream_flush
                    .get_or_insert_with(|| Instant::now() + STREAM_INTERVAL);
            } else {
                self.stream_flush = None;
                self.publish_current();
            }
        }
    }

    fn project_failure(&mut self, error: &Value) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let native = error["codexErrorInfo"].to_string().to_ascii_lowercase();
        let limited = native.contains("usagelimit")
            || native.contains("ratelimit")
            || native.contains("quota");
        let reset_at = if limited {
            self.state
                .codex
                .catalog
                .reset_at(field(&turn.run, "providerInstanceId"))
        } else {
            None
        };
        let failure = json!({"class":if limited {"usage_limit"} else {"provider_error"},
            "message":if limited {"Codex usage limit reached"} else {"Codex could not complete the turn"},
            "code":if limited {"usage_limit"} else {"codex_turn_failed"},"retryable":null,"resetAt":reset_at});
        let _ = turn.item(
            &self.state.db,
            "error",
            "error",
            json!({"failure":failure}),
            "failed",
            None,
        );
    }

    fn record_steer(&self, steer: &Steering) -> Result<i64, String> {
        let turn = self.turn.as_ref().ok_or("Codex turn is closed")?;
        let cmd = &steer.command.body;
        write(&self.state.db, &self.thread, Some(cmd), |conn, ts, seq| {
            if let Some(mut run) = steer.promoted_run.clone() {
                projection::terminalize(&mut run, "cancelled", ts);
                run["queuePosition"] = Value::Null;
                let id = field(cmd, "messageId");
                conn.execute(
                    "UPDATE orchestration_v2_projection_messages SET run_id=?2 WHERE message_id=?1",
                    params![id, turn.run["id"].as_str()],
                )?;
                persist(
                    conn,
                    &self.thread,
                    Record::Run,
                    &mut run,
                    ts,
                    field(cmd, "commandId"),
                    seq,
                )?;
                let mut node = projection::root_node(&run);
                projection::terminalize(&mut node, "cancelled", ts);
                persist(
                    conn,
                    &self.thread,
                    Record::Node,
                    &mut node,
                    ts,
                    field(cmd, "commandId"),
                    seq,
                )?;
            }
            projection::record_input(conn, &turn.run, cmd, "steer", ts, seq)
        })
    }
}

async fn wait(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        std::future::pending().await
    }
}

async fn receive(live: &mut Option<Live>) -> Result<Value, String> {
    live.as_mut().unwrap().wire.next().await
}

fn capabilities() -> Value {
    json!({
        "sessions":{"supportsMultipleProviderThreadsPerSession":false,"supportsModelSwitchInSession":true,"supportsProviderSwitchingViaHandoff":false,"supportsRuntimeModeSwitchInSession":true,"pendingRequestsSurviveRestart":false},
        "threads":{"canCreateEmptyThread":true,"canReadThreadSnapshot":false,"canRollbackThread":false,"canForkThread":false,"canForkFromTurn":false,"canForkFromSubagentThread":false,"exposesNativeThreadId":true},
        "turns":{"exposesNativeTurnId":true,"emitsTurnStarted":true,"emitsTurnCompleted":true,"supportsInterrupt":true,"supportsActiveSteering":true,"activeSteeringAcceptsAttachments":true,"supportsSteeringByInterruptRestart":false,"supportsQueuedMessages":true,"terminalStatusQuality":"strong"},
        "streaming":{"streamsAssistantText":true,"streamsReasoning":true,"streamsToolOutput":true,"streamsPlanText":true,"emitsMessageCompleted":true},
        "tools":{"exposesToolItemIds":true,"emitsToolStarted":true,"emitsToolCompleted":true,"emitsToolOutput":true,"supportsMcpTools":true,"supportsDynamicToolCallbacks":false},
        "approvals":{"supportsCommandApproval":true,"supportsFileReadApproval":false,"supportsFileChangeApproval":true,"supportsApplyPatchApproval":true,"approvalsHaveNativeRequestIds":true,"approvalCallbacksAreLiveOnly":true,"approvalsCanOriginateFromSubagents":true},
        "planning":{"emitsPlanUpdated":true,"emitsTodoList":true,"emitsProposedPlan":true,"supportsStructuredQuestions":true,"planDeltasHaveItemIds":true},
        "subagents":{"supportsSubagents":true,"exposesSubagentThreadIds":false,"emitsSubagentLifecycle":true,"canWaitForSubagents":false,"canCloseSubagents":false,"canForkSubagentThread":false},
        "context":{"acceptsSystemContext":false,"acceptsDeveloperContext":false,"acceptsSyntheticUserContext":false,"canGenerateSummaries":false,"canConsumeHandoffSummaries":false,"supportsDeltaHandoff":false,"supportsFullThreadHandoff":false,"maxRecommendedHandoffChars":null},
        "checkpointing":{"appCanCheckpointFilesystem":false,"supportsNestedCheckpointScopes":false,"providerCanRollbackConversation":false,"providerRollbackReturnsSnapshot":false,"providerCanReadConversationSnapshot":false},
        "identity":{"nativeThreadIds":"strong","nativeTurnIds":"strong","nativeItemIds":"strong","nativeRequestIds":"strong"},
        "runtimePolicy":{"enforcement":"native"}
    })
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
