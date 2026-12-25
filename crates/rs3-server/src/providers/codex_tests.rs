use super::*;
use crate::{auth::Auth, bootstrap::Bootstrap, db::Database, settings::SettingsStore};
use std::path::PathBuf;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::sync::broadcast;
use tokio::time::timeout;

const BASE: &str = include_str!(
    "../../../../apps/server/src/orchestration-v2/testkit/fixtures/simple/codex_transcript.ndjson"
);
const APPROVAL: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/tool_call_read_only_on_request/codex_transcript.ndjson");
const QUESTIONS: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/plan_questions/codex_transcript.ndjson");
const STREAM: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/command_output_streaming/codex_transcript.ndjson");
const PLAN: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/proposed_plan/codex_transcript.ndjson");
const STEER: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/message_steering/codex_transcript.ndjson");
const STOP: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/turn_interrupt/codex_transcript.ndjson");
const RESUME: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/provider_thread_resume/codex_transcript.ndjson");

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("codex-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn state(&self) -> Arc<AppState> {
        let state = Arc::new(AppState::new(
            Bootstrap {
                mode: "web".into(),
                port: 0,
                host: "127.0.0.1".into(),
                t3_home: self.0.to_string_lossy().into(),
                desktop_bootstrap_token: None,
                desktop_readiness_secret: None,
            },
            self.0.clone(),
            Database::open_in_memory(),
            Auth::load(&self.0, None).unwrap(),
            SettingsStore::load(&self.0).unwrap(),
            None,
        ));
        state
            .db
            .mutate_project(
                &json!({
                    "type":"project.create","commandId":"scratch-project","projectId":"scratch",
                    "workspaceRoot": self.0.to_string_lossy(), "title":"Scratch"
                }),
                &crate::threads::now(),
            )
            .unwrap();
        state
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Peer {
    input: Lines<BufReader<ReadHalf<DuplexStream>>>,
    output: WriteHalf<DuplexStream>,
}

impl Peer {
    fn install(state: &AppState) -> Self {
        let (wire, socket) = Wire::pair();
        state.codex.test_wires.lock().unwrap().push_back(wire);
        let (input, output) = tokio::io::split(socket);
        Self {
            input: BufReader::new(input).lines(),
            output,
        }
    }

    async fn read(&mut self) -> Value {
        let line = self
            .input
            .next_line()
            .await
            .unwrap()
            .expect("Codex request");
        serde_json::from_str(&line).unwrap()
    }

    async fn send(&mut self, frame: Value) {
        self.output
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn request(&mut self, method: &str) -> Value {
        let frame = self.read().await;
        assert_eq!(frame["method"], method);
        frame
    }

    async fn reply(&mut self, req: &Value, mut recorded: Value) {
        recorded["id"] = req["id"].clone();
        self.send(recorded).await;
    }

    async fn initialize(&mut self) {
        let request = self.request("initialize").await;
        assert_eq!(request["params"]["capabilities"]["experimentalApi"], true);
        self.reply(&request, recorded(BASE, "initialize")).await;
        self.request("initialized").await;
    }
}

fn frames(tape: &str, label: &str) -> Vec<Value> {
    tape.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|v| v["type"] == "emit_inbound" && v["label"] == label)
        .map(|v| v["frame"].clone())
        .collect()
}

fn recorded(tape: &str, label: &str) -> Value {
    frames(tape, label).into_iter().next().unwrap()
}

fn route(mut frame: Value, thread: &Value, turn: &Value) -> Value {
    frame["params"]["threadId"] = thread.clone();
    if frame["params"].get("turnId").is_some() {
        frame["params"]["turnId"] = turn.clone();
    }
    if frame["params"]["turn"].is_object() {
        frame["params"]["turn"]["id"] = turn.clone();
    }
    frame
}

async fn projection_after(
    state: &AppState,
    changes: &mut broadcast::Receiver<(String, Value)>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    loop {
        if let Some(projection) = state.db.thread_projection("thread-1") {
            if predicate(&projection) {
                return projection;
            }
        }
        let _ = changes.recv().await.unwrap();
    }
}

async fn send(state: &Arc<AppState>, id: &str, text: &str, mode: Value) -> i64 {
    dispatch(
        state,
        &json!({"type":"message.dispatch","threadId":"thread-1","commandId":id,
        "messageId":id,"text":text,"attachments":[],"dispatchMode":mode}),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn recorded_session_streams_waits_for_responses_and_controls_the_native_turn() {
    timeout(Duration::from_secs(8),async {
        let home=TestHome::new();
        let state=home.state();
        let mut changes=state.thread_changes.subscribe();
        let mut peer=Peer::install(&state);
        state.settings.apply_patch(&json!({"providerInstances":{"codex":{"driver":"codex","usageAccess":"allowed"}}}));
        let launched=crate::threads::launch_thread(&state,&json!({"threadId":"thread-1","projectId":"scratch",
            "modelSelection":{"instanceId":"codex","model":"Default"},"runtimeMode":"approval-required",
            "interactionMode":"plan","commandId":"launch","initialMessage":{"text":"First turn","messageId":"m0","attachments":[]}})).await.unwrap();
        assert_eq!(launched["threadId"],"thread-1");
        peer.initialize().await;
        let open=peer.request("thread/start").await;
        assert!(open["params"].get("model").is_none());
        let reply=recorded(BASE,"thread/start");
        let native=reply["result"]["thread"]["id"].clone();
        peer.reply(&open,reply).await;
        let start=peer.request("turn/start").await;
        assert_eq!(start["params"]["approvalPolicy"],"untrusted");
        assert_eq!(start["params"]["sandboxPolicy"]["type"],"readOnly");
        assert_eq!(start["params"]["collaborationMode"]["mode"],"plan");
        assert_eq!(start["params"]["input"][0]["text"],"First turn");
        let reply=recorded(BASE,"turn/start");
        let turn=reply["result"]["turn"]["id"].clone();
        peer.reply(&start,reply).await;

        let streamed=recorded(STREAM,"item/agentMessage/delta");
        let delta=streamed["params"]["delta"].clone();
        peer.send(route(streamed,&native,&turn)).await;
        let approval=recorded(APPROVAL,"item/commandExecution/requestApproval");
        peer.send(route(approval.clone(),&native,&turn)).await;
        let projection=projection_after(&state,&mut changes,|p|p["runtimeRequests"][0]["status"]=="pending").await;
        assert!(projection["messages"].as_array().unwrap().iter().any(|m|m["streaming"]==true && m["text"]==delta));
        let run=projection["runs"][0]["id"].clone();
        let response=json!({"type":"runtime-request.respond","threadId":"thread-1","commandId":"approval",
            "requestId":projection["runtimeRequests"][0]["id"],"decision":"decline"});
        let seq=dispatch(&state,&response).await.unwrap();
        assert_eq!(dispatch(&state,&response).await.unwrap(),seq);
        assert_eq!(peer.read().await,json!({"id":approval["id"],"result":{"decision":"decline"}}));

        let question=recorded(QUESTIONS,"item/tool/requestUserInput");
        let question_id=field(&question["params"]["questions"][0],"id");
        let label=field(&question["params"]["questions"][0]["options"][0],"label");
        peer.send(route(question.clone(),&native,&turn)).await;
        let p=projection_after(&state,&mut changes,|p|p["runtimeRequests"].as_array().unwrap().iter()
            .any(|r|r["kind"]=="user_input" && r["status"]=="pending")).await;
        let request=p["runtimeRequests"].as_array().unwrap().iter().find(|r|r["kind"]=="user_input").unwrap();
        dispatch(&state,&json!({"type":"runtime-request.respond","threadId":"thread-1","commandId":"question",
            "requestId":request["id"],"answers":{(question_id):label}})).await.unwrap();
        assert_eq!(peer.read().await,json!({"id":question["id"],"result":{"answers":{(question_id):{"answers":[label]}}}}));

        let mode=json!({"type":"queue_after_active"});
        let queued=send(&state,"queued","Queued follow-up",mode.clone()).await;
        assert_eq!(send(&state,"queued","Queued follow-up",mode).await,queued);
        let steer=tokio::spawn({
            let state=state.clone();
            async move {
                dispatch(&state,&json!({"type":"message.dispatch","threadId":"thread-1","commandId":"steer",
                    "messageId":"steer","text":"Latest instruction","attachments":[],
                    "deliveryIntent":"auto","dispatchMode":{"type":"start_immediately"}})).await.unwrap()
            }
        });
        let steer_request=peer.request("turn/steer").await;
        assert_eq!(steer_request["params"]["expectedTurnId"],turn);
        assert_eq!(steer_request["params"]["input"][0]["text"],"Latest instruction");
        let mut reply=recorded(STEER,"turn/steer");
        reply["result"]["turnId"]=turn.clone();
        peer.reply(&steer_request,reply).await;
        steer.await.unwrap();
        let p=state.db.thread_projection("thread-1").unwrap();
        assert_eq!(p["runs"][1]["status"],"queued");
        assert!(p["turnItems"].as_array().unwrap().iter().any(|v|v["inputIntent"]=="steer" && v["runId"]==run));

        let tool=recorded(STREAM,"item/commandExecution/outputDelta");
        let output=tool["params"]["delta"].clone();
        peer.send(route(tool,&native,&turn)).await;
        peer.send(json!({"method":"thread/tokenUsage/updated","params":{"threadId":native,"turnId":turn,
            "tokenUsage":{"last":{"totalTokens":12,"inputTokens":8,"cachedInputTokens":1,"outputTokens":4,"reasoningOutputTokens":0},
            "modelContextWindow":128000}}})).await;
        peer.send(route(recorded(PLAN,"item/plan/delta"),&native,&turn)).await;
        let p=projection_after(&state,&mut changes,|p|p["plans"][0]["status"]=="draft").await;
        assert!(p["turnItems"].as_array().unwrap().iter().any(|v|v["type"]=="command_execution" && v["output"]==output));
        assert_eq!(p["providerTurns"][0]["tokenUsage"]["usedTokens"],12);
        assert_eq!(p["providerTurns"][0]["tokenUsage"]["maxTokens"],128000);

        dispatch(&state,&json!({"type":"thread.stop","threadId":"thread-1","commandId":"stop"})).await.unwrap();
        let interrupt=peer.request("turn/interrupt").await;
        assert_eq!(interrupt["params"],json!({"threadId":native,"turnId":turn}));
        peer.reply(&interrupt,recorded(STOP,"turn/interrupt")).await;
        peer.send(route(recorded(STOP,"turn/completed"),&native,&turn)).await;
        let p=projection_after(&state,&mut changes,|p|p["runs"][0]["status"]=="interrupted").await;
        assert_eq!(p["runs"][1]["queueHeld"],true);
        assert!(p["turnItems"].as_array().unwrap().iter().all(|v|v["streaming"]!=true));

        force_stop(&state,&json!({"threadId":"thread-1"})).await.unwrap();
        let mut resumed=Peer::install(&state);
        dispatch(&state,&json!({"type":"queue.resume","threadId":"thread-1","commandId":"unhold"})).await.unwrap();
        resumed.initialize().await;
        let native_resume=resumed.request("thread/resume").await;
        assert_eq!(native_resume["params"]["threadId"],native);
        assert_eq!(native_resume["params"]["sandbox"],"read-only");
        assert_eq!(native_resume["params"]["approvalPolicy"],"untrusted");
        assert_eq!(native_resume["params"]["config"]["shell_environment_policy.set.T3CODE_THREAD_ID"],"thread-1");
        let mut resume_reply=recorded(RESUME,"thread/resume");
        resume_reply["result"]["thread"]["id"]=native.clone();
        resumed.reply(&native_resume,resume_reply).await;
        let second=resumed.request("turn/start").await;
        assert_eq!(second["params"]["input"][0]["text"],"Queued follow-up");
        let mut second_reply=recorded(BASE,"turn/start");
        let second_turn=json!("next-native-turn");
        second_reply["result"]["turn"]["id"]=second_turn.clone();
        resumed.reply(&second,second_reply).await;
        let plan_final=frames(PLAN,"item/completed").into_iter().find(|f|f["params"]["item"]["type"]=="plan").unwrap();
        resumed.send(route(plan_final,&native,&second_turn)).await;
        resumed.send(route(recorded(BASE,"turn/completed"),&native,&second_turn)).await;
        let p=projection_after(&state,&mut changes,|p|p["runs"][1]["status"]=="completed").await;
        assert_eq!(p["providerThreads"].as_array().unwrap().len(),1);
        assert!(p["plans"].as_array().unwrap().iter().any(|plan|plan["status"]=="active"));

        state.codex.retire("thread-1");
        assert!(resumed.input.next_line().await.unwrap().is_none());
    }).await.unwrap();
}

#[test]
fn attachments_are_local_and_bound_to_the_thread() {
    let home = TestHome::new();
    let dir = home.0.join("userdata").join("attachments");
    std::fs::create_dir_all(&dir).unwrap();
    let id = format!("thread-1-{}", uuid::Uuid::new_v4());
    let image = dir.join(format!("{id}.png"));
    std::fs::write(&image, b"png").unwrap();
    let message = json!({"text":"","attachments":[{"type":"image","id":id,"name":"upload.png","mimeType":"image/png","sizeBytes":3}]});
    let path = image.canonicalize().unwrap();
    assert_eq!(
        input::turn_input(&home.0, "thread-1", &message).unwrap(),
        vec![
            json!({"type":"text","text":format!("[Attached image \"upload.png\" is saved at: {}]", path.display()),"text_elements":[]}),
            json!({"type":"localImage","path":path})
        ]
    );
    assert!(input::turn_input(&home.0, "thread-2", &message).is_err());
    let mut invalid = message.clone();
    invalid["attachments"][0]["id"] = json!("../another.png");
    assert!(input::turn_input(&home.0, "thread-1", &invalid).is_err());
    let pending = format!("pending-{}", uuid::Uuid::new_v4());
    std::fs::write(dir.join(format!("{pending}.png")), b"png").unwrap();
    let mut message = message;
    message["attachments"][0]["id"] = json!(pending);
    input::claim_attachments(&home.0, "thread-1", &mut message).unwrap();
    let claimed = field(&message["attachments"][0], "id");
    assert!(claimed.starts_with("thread-1-"));
    std::fs::remove_file(dir.join(format!("{pending}.png"))).unwrap();
    assert!(input::turn_input(&home.0, "thread-1", &message).is_ok());
}

#[test]
fn client_delivery_intent_steers_a_running_codex_turn() {
    let projection = json!({
        "runs":[{"id":"run-1","status":"running","rootNodeId":"node:run-1","userMessageId":"m0","activeAttemptId":"attempt:run-1:1","providerThreadId":"provider-thread:codex:codex:native"}],
        "providerTurns":[{"nodeId":"node:run-1","runAttemptId":"attempt:run-1:1","status":"running"}],
        "providerThreads":[{"id":"provider-thread:codex:codex:native","providerSessionId":"session-1"}],
        "providerSessions":[{"id":"session-1","capabilities":{"turns":{"supportsActiveSteering":true,"supportsQueuedMessages":true}}}],
        "messages":[{"id":"m0","text":"First","attachments":[]}]
    });
    assert_eq!(
        input::resolve_dispatch_mode(
            &json!({"text":"Follow up","attachments":[],"deliveryIntent":"auto","dispatchMode":{"type":"start_immediately"}}),
            Some(&projection),
            Some("run-1"),
            false,
        ),
        json!({"type":"steer_active","targetRunId":"run-1"})
    );
    assert_eq!(
        input::resolve_dispatch_mode(
            &json!({"text":"/compact","attachments":[],"deliveryIntent":"auto","dispatchMode":{"type":"start_immediately"}}),
            Some(&projection),
            Some("run-1"),
            false,
        ),
        json!({"type":"queue_after_active"})
    );
}

#[test]
fn restart_expires_live_requests_and_holds_queued_runs() {
    let home = TestHome::new();
    let state = home.state();
    let timestamp = now();
    let thread = json!({"id":"thread-1","projectId":"scratch","providerInstanceId":"codex","createdAt":timestamp,
        "updatedAt":timestamp,"modelSelection":{"instanceId":"codex","model":"fixture"}});
    state
        .db
        .create_thread(&thread, "create", &timestamp)
        .unwrap();
    projection::enqueue(
        &state.db,
        &thread,
        &json!({"messageId":"m0","text":"First"}),
    )
    .unwrap();
    let mut run = projection::queued(&state.db, "thread-1").unwrap().remove(0);
    projection::update_run(&state.db, &mut run, "starting", None).unwrap();
    let mut turn = Turn::open(&state.db, run, "native", "turn", "session").unwrap();
    turn.request(
        &state.db,
        "approval",
        "native-request",
        "command",
        "session",
        json!({"requestKind":"command"}),
    )
    .unwrap();
    projection::enqueue(
        &state.db,
        &thread,
        &json!({"messageId":"m1","text":"Second"}),
    )
    .unwrap();
    crate::codex_store::recover(&state.db);
    let p = state.db.thread_projection("thread-1").unwrap();
    assert_eq!(p["runs"][0]["status"], "interrupted");
    assert_eq!(p["runs"][1]["status"], "queued");
    assert_eq!(p["runs"][1]["queueHeld"], true);
    assert_eq!(p["runtimeRequests"][0]["status"], "expired");
    assert_eq!(
        p["runtimeRequests"][0]["responseCapability"]["type"],
        "not_resumable"
    );
    assert_eq!(
        projection::saved_native(&state.db, "thread-1", "codex").as_deref(),
        Some("native")
    );
}

#[tokio::test]
async fn prepared_run_waits_for_release_and_accepts_input_and_stop_during_startup() {
    timeout(Duration::from_secs(8), async {
        let home = TestHome::new();
        let state = home.state();
        let mut changes = state.thread_changes.subscribe();
        let mut peer = Peer::install(&state);
        crate::threads::launch_thread(&state, &json!({
            "threadId":"thread-1", "projectId":"scratch", "commandId":"launch"
        })).await.unwrap();
        send(&state, "prepared", "Prepared turn", json!({
            "type":"defer_start", "workspaceStrategy":{"type":"root"}
        })).await;
        let p = state.db.thread_projection("thread-1").unwrap();
        let run = p["runs"][0]["id"].clone();
        assert_eq!(p["runs"][0]["status"], "preparing");
        assert!(p["providerSessions"].as_array().unwrap().is_empty());
        dispatch(&state, &json!({
            "type":"prepared-run.progress", "threadId":"thread-1", "commandId":"progress", "runId":run, "phase":"setup"
        })).await.unwrap();
        let p = state.db.thread_projection("thread-1").unwrap();
        assert!(p["turnItems"].as_array().unwrap().iter().any(|item|item["title"]=="Starting setup script"));
        dispatch(&state, &json!({
            "type":"prepared-run.fail", "threadId":"thread-1", "commandId":"failed-preparation", "runId":run,
            "failure":{"class":"validation_error","code":null,"message":"Setup failed","retryable":true}
        })).await.unwrap();
        assert_eq!(state.db.thread_projection("thread-1").unwrap()["runs"][0]["status"],"failed");
        dispatch(&state, &json!({
            "type":"prepared-run.retry", "threadId":"thread-1", "commandId":"retry-preparation", "runId":run
        })).await.unwrap();
        dispatch(&state, &json!({
            "type":"prepared-run.release", "threadId":"thread-1", "commandId":"release", "runId":run
        })).await.unwrap();
        peer.initialize().await;
        let open = peer.request("thread/start").await;
        let reply = recorded(BASE,"thread/start");
        let native = reply["result"]["thread"]["id"].clone();
        peer.reply(&open,reply).await;
        let start = peer.request("turn/start").await;
        assert_eq!(start["params"]["input"][0]["text"],"Prepared turn");

        send(&state, "queued-during-start", "Follow-up", json!({"type":"queue_after_active"})).await;
        assert_eq!(state.db.thread_projection("thread-1").unwrap()["runs"][1]["status"],"queued");
        let stop = state.codex.send(&state,"thread-1",json!({
            "type":"run.interrupt", "threadId":"thread-1", "commandId":"early-stop", "runId":run, "holdQueue":true
        }));
        let reply = recorded(STOP,"turn/start");
        let turn = reply["result"]["turn"]["id"].clone();
        peer.reply(&start,reply).await;
        let interrupt = peer.request("turn/interrupt").await;
        assert_eq!(interrupt["params"],json!({"threadId":native,"turnId":turn}));
        stop.await.unwrap().unwrap();
        peer.reply(&interrupt,recorded(STOP,"turn/interrupt")).await;
        peer.send(route(recorded(STOP,"turn/completed"),&native,&turn)).await;
        let p=projection_after(&state,&mut changes,|p|p["runs"][0]["status"]=="interrupted").await;
        assert_eq!(p["runs"][1]["queueHeld"],true);
        assert!(p["turnItems"].as_array().unwrap().iter().any(|item|item["title"]=="Workspace ready" && item["status"]=="completed"));
        state.codex.retire("thread-1");
        assert!(peer.input.next_line().await.unwrap().is_none());
    }).await.unwrap();
}

#[tokio::test]
async fn replay_routes_a_nested_subagent_approval_to_its_own_node() {
    const NESTED: &str = include_str!("../../../../apps/server/src/orchestration-v2/testkit/fixtures/subagent_v2_nested_approval/codex_transcript.ndjson");
    timeout(Duration::from_secs(8), async {
        let home = TestHome::new();
        let state = home.state();
        let mut changes = state.thread_changes.subscribe();
        let mut peer = Peer::install(&state);
        crate::threads::launch_thread(&state, &json!({
            "threadId":"thread-1", "projectId":"scratch", "commandId":"launch", "runtimeMode":"approval-required",
            "initialMessage":{"text":"Review the fixture","messageId":"m0","attachments":[]}
        })).await.unwrap();
        peer.initialize().await;
        let open=peer.request("thread/start").await;
        let started=recorded(NESTED,"thread/start");
        let native=started["result"]["thread"]["id"].clone();
        peer.reply(&open,started).await;
        let start=peer.request("turn/start").await;
        peer.reply(&start,recorded(NESTED,"turn/start")).await;

        let mut answered=false;
        for entry in NESTED.lines().map(|line|serde_json::from_str::<Value>(line).unwrap()) {
            if entry["type"]!="emit_inbound" {
                continue;
            }
            let frame=&entry["frame"];
            if frame["params"]["item"]["type"]=="subAgentActivity" {
                peer.send(frame.clone()).await;
            } else if frame["method"]=="item/commandExecution/requestApproval" {
                peer.send(frame.clone()).await;
                let p=projection_after(&state,&mut changes,|p|p["runtimeRequests"][0]["status"]=="pending").await;
                let agents=p["subagents"].as_array().unwrap();
                let relay=agents.iter().find(|agent|agent["title"]=="/root/relay").unwrap();
                let writer=agents.iter().find(|agent|agent["title"]=="/root/relay/writer").unwrap();
                assert_eq!(writer["parentNodeId"],relay["id"]);
                let request = &p["runtimeRequests"][0];
                let approval=p["nodes"].as_array().unwrap().iter().find(|node|node["id"]==request["nodeId"]).unwrap();
                assert_eq!(approval["parentNodeId"],writer["id"]);
                dispatch(&state,&json!({
                    "type":"runtime-request.respond","threadId":"thread-1","commandId":"nested-decline",
                    "requestId":request["id"],"decision":"decline"
                })).await.unwrap();
                assert_eq!(peer.read().await,json!({"id":frame["id"],"result":{"decision":"decline"}}));
                answered=true;
            } else if frame["method"]=="turn/completed" && frame["params"]["threadId"]==native {
                peer.send(frame.clone()).await;
            }
        }
        assert!(answered);
        let p=projection_after(&state,&mut changes,|p|p["runs"][0]["status"]=="completed").await;
        assert!(p["subagents"].as_array().unwrap().iter().all(|agent|agent["status"]=="completed"));
        assert_eq!(p["runtimeRequests"][0]["status"],"resolved");
        state.codex.retire("thread-1");
        assert!(peer.input.next_line().await.unwrap().is_none());
    }).await.unwrap();
}

#[test]
fn service_tier_option_reads_explicit_tier_and_fast_mode_fallback() {
    assert_eq!(
        input::service_tier(&json!({"options":[{"id":"serviceTier","value":"flex"}]})),
        Some("flex")
    );
    assert_eq!(
        input::service_tier(&json!({"options":[{"id":"serviceTier","value":"default"}]})),
        Some("default")
    );
    assert_eq!(
        input::service_tier(&json!({"options":[{"id":"fastMode","value":true}]})),
        Some("fast")
    );
    assert_eq!(
        input::service_tier(&json!({"options":[{"id":"fastMode","value":false}]})),
        None
    );
    assert_eq!(input::service_tier(&json!({"options":[]})), None);
}

#[tokio::test]
async fn model_selection_update_applies_service_tier_live_on_active_codex_turn() {
    timeout(Duration::from_secs(8), async {
        let home = TestHome::new();
        let state = home.state();
        let mut peer = Peer::install(&state);
        crate::threads::launch_thread(
            &state,
            &json!({"threadId":"thread-1","projectId":"scratch","commandId":"launch"}),
        )
        .await
        .unwrap();
        send(
            &state,
            "m1",
            "Start work",
            json!({"type":"start_immediately"}),
        )
        .await;
        peer.initialize().await;
        let open = peer.request("thread/start").await;
        let started = recorded(BASE, "thread/start");
        let native = started["result"]["thread"]["id"].clone();
        peer.reply(&open, started).await;
        let start = peer.request("turn/start").await;
        peer.reply(&start, recorded(BASE, "turn/start")).await;

        let update = tokio::spawn({
            let state = state.clone();
            async move {
                dispatch(
                    &state,
                    &json!({
                        "type":"thread.model-selection.set",
                        "threadId":"thread-1",
                        "commandId":"ms-live",
                        "modelSelection":{
                            "instanceId":"codex",
                            "model":"fixture",
                            "options":[{"id":"serviceTier","value":"fast"}]
                        }
                    }),
                )
                .await
            }
        });
        let settings_req = peer.request("thread/settings/update").await;
        assert_eq!(
            settings_req["params"],
            json!({"threadId": native, "serviceTier": "fast"})
        );
        peer.reply(
            &settings_req,
            json!({"id": settings_req["id"], "result": {}}),
        )
        .await;
        update.await.unwrap().unwrap();
        let p = state.db.thread_projection("thread-1").unwrap();
        assert_eq!(p["thread"]["modelSelection"]["options"][0]["value"], "fast");
        state.codex.retire("thread-1");
        assert!(peer.input.next_line().await.unwrap().is_none());
    })
    .await
    .unwrap();
}
