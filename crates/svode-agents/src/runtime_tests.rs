use std::time::Duration;

use serde_json::{Value, json};
#[cfg(unix)]
use svode_core::process::probes;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

use super::*;
use crate::activity::{
    Change, DetailBlock, FieldInput, HistorySource, HistoryState, ItemKind, ItemStatus,
    MediaOutcome, MessageSegment, ToolKind, TurnPhase, UnavailableReason,
};
use crate::host::{AgentSetupHost, session_types::ActivityMessage, sessions::AgentSessionHost};
use crate::identity::IdentityNamespace;
use crate::interaction::FieldValue;
use crate::prompt::PromptPart;
use crate::status::{SessionState, SessionStatus};
use crate::writer::WriterRefusal;

/// The agent end of an in-memory ACP transport, driven step by step.
struct ScriptedAgent {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    output: WriteHalf<DuplexStream>,
}

impl ScriptedAgent {
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("agent waits for a message")
            .unwrap()
            .expect("client stream is open");
        serde_json::from_str(&line).unwrap()
    }

    /// Next message must be a request or notification with this method.
    async fn expect(&mut self, method: &str) -> Value {
        let message = self.recv().await;
        assert_eq!(message["method"], method, "unexpected message {message}");
        message
    }

    async fn send(&mut self, message: Value) {
        self.output
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await;
    }

    async fn update(&mut self, session: &str, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session, "update": update }
        }))
        .await;
    }

    /// Answers `initialize` and `session/new` with session id `s1`.
    async fn open_session(&mut self) {
        self.open_session_declaring(
            json!({ "loadSession": true, "sessionCapabilities": { "list": {} } }),
        )
        .await;
    }

    async fn open_session_declaring(&mut self, agent_capabilities: Value) {
        self.initialize(agent_capabilities).await;
        let new_session = self.expect("session/new").await;
        self.reply(&new_session, json!({ "sessionId": "s1" })).await;
    }

    async fn initialize(&mut self, agent_capabilities: Value) {
        let initialize = self.expect("initialize").await;
        let capabilities = &initialize["params"]["clientCapabilities"];
        assert_eq!(capabilities["elicitation"], json!({ "form": {} }));
        self.reply(
            &initialize,
            json!({
                "protocolVersion": 1,
                "agentCapabilities": agent_capabilities,
                "agentInfo": { "name": "scripted", "version": "1.0.0" }
            }),
        )
        .await;
    }

    /// Nothing reaches the agent for a while.
    async fn silent(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(100), self.lines.next_line()).await;
        assert!(next.is_err(), "unexpected message {next:?}");
    }
}

fn launch() -> AcpLaunch {
    AcpLaunch {
        agent: "scripted".into(),
        program: PathBuf::from("scripted"),
        args: Vec::new(),
        environment: None,
        env: BTreeMap::new(),
        cwd: PathBuf::from("/project"),
        acp_id_is_native: false,
        lists_catalog: false,
        read_only_open: false,
        reads_during_external_turn: false,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    }
}

fn attached(runtime: &AgentRuntime) -> (ConnectionId, ScriptedAgent) {
    attached_with(runtime, &launch())
}

fn attached_with(runtime: &AgentRuntime, launch: &AcpLaunch) -> (ConnectionId, ScriptedAgent) {
    let (client, agent) = tokio::io::duplex(4 * 1024 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (agent_read, agent_write) = tokio::io::split(agent);
    let id = runtime.attach(launch, client_read, client_write, None, false, None);
    (
        id,
        ScriptedAgent {
            lines: BufReader::new(agent_read).lines(),
            output: agent_write,
        },
    )
}

async fn session(runtime: &AgentRuntime) -> (ConnectionId, SessionKey, ScriptedAgent) {
    let (id, mut agent) = attached(runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    (id, key, agent)
}

/// Collects deltas until `done` holds for the snapshot they build.
async fn follow(
    subscription: &mut SessionSubscription,
    done: impl Fn(&SessionSnapshot) -> bool,
) -> Vec<SessionDelta> {
    let mut deltas = Vec::new();
    while !done(&subscription.snapshot) {
        let delta = tokio::time::timeout(Duration::from_secs(5), subscription.deltas.recv())
            .await
            .expect("runtime delivers the next delta")
            .unwrap();
        assert!(
            subscription.snapshot.apply(&delta),
            "seq must be monotonic without gaps"
        );
        deltas.push(delta);
    }
    deltas
}

fn idle(snapshot: &SessionSnapshot) -> bool {
    snapshot.turn.phase == TurnPhase::None && snapshot.turn.turn_id.is_some()
}

#[tokio::test]
async fn a_turn_streams_ordered_deltas_and_ends_with_the_agent_stop_reason() {
    let runtime = AgentRuntime::default();
    let (connection, key, mut agent) = session(&runtime).await;
    assert_eq!(key.namespace, crate::identity::IdentityNamespace::Acp);
    let status = runtime.connection_status(connection).unwrap();
    assert_eq!(status.state, ConnectionState::Ready);
    assert!(status.agent.unwrap().capabilities.list_sessions);

    let mut subscription = runtime.subscribe(&key).unwrap();
    let turn = runtime
        .prompt(&key, &[PromptPart::text("Say hello")])
        .unwrap();
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(prompt["params"]["prompt"][0]["text"], "Say hello");
    agent
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hello" } }))
        .await;
    agent
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": " world" } }))
        .await;
    agent
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read file", "kind": "read", "status": "in_progress" }))
        .await;
    agent
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "file body" } }] }))
        .await;
    agent
        .update("s1", json!({ "sessionUpdate": "plan", "entries": [{ "content": "Step", "priority": "high", "status": "completed" }] }))
        .await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "future_update", "anything": true }),
        )
        .await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;

    follow(&mut subscription, idle).await;
    let fresh = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        subscription.snapshot, fresh,
        "snapshot + deltas = runtime state"
    );

    let items = &fresh.items;
    assert_eq!(
        items[0].kind,
        ItemKind::UserMessage {
            segments: Vec::new()
        }
    );
    assert_eq!(items[0].turn_id.as_deref(), Some(turn.as_str()));
    let message = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AgentMessage { .. }))
        .unwrap();
    assert_eq!(message.summary, "Hello world");
    let tool = items.iter().find(|item| item.id == "t1").unwrap();
    assert_eq!(tool.summary, "Read file");
    assert_eq!(tool.status, Some(ItemStatus::Completed));
    assert!(tool.has_detail);
    assert_eq!(
        runtime.detail(&key, "t1"),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "file body".into()
            }]
        }
    );
    assert!(items.iter().any(|item| item.kind
        == ItemKind::Generic {
            label: "future_update".into()
        }));
    let plan = items
        .iter()
        .find(|item| item.id == format!("plan:{turn}"))
        .unwrap();
    assert!(matches!(&plan.kind, ItemKind::Plan { entries } if entries.len() == 1));
    assert_eq!(
        fresh.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::EndTurn)
        })
    );
}

#[tokio::test]
async fn a_prompt_during_an_active_turn_is_rejected_without_a_queue() {
    let runtime = AgentRuntime::default();
    let (_, key, mut agent) = session(&runtime).await;
    runtime.prompt(&key, &[PromptPart::text("first")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("second")]),
        Err(AgentRuntimeError::TurnActive)
    );
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.turn.status.state,
        SessionState::Running
    );
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    follow(&mut subscription, idle).await;
    runtime.prompt(&key, &[PromptPart::text("third")]).unwrap();
    let next = agent.expect("session/prompt").await;
    assert_eq!(next["params"]["prompt"][0]["text"], "third");
}

#[tokio::test]
async fn cancel_answers_the_pending_permission_and_waits_for_the_agent() {
    let runtime = AgentRuntime::default();
    let (_, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("edit")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .send(json!({
            "jsonrpc": "2.0",
            "id": "perm-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": { "toolCallId": "t1", "title": "Write a.md" },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
                ]
            }
        }))
        .await;
    follow(&mut subscription, |snapshot| {
        matches!(
            snapshot.turn.status.state,
            SessionState::RequiresAction { .. }
        )
    })
    .await;
    let pending = subscription.snapshot.pending.clone().unwrap();
    assert_eq!(pending.title, "Write a.md");
    assert_eq!(pending.options.len(), 2);
    assert_eq!(
        subscription.snapshot.turn.status.state,
        SessionState::RequiresAction {
            request: InteractionKind::Permission
        }
    );

    runtime.cancel(&key).unwrap();
    let answer = agent.recv().await;
    assert_eq!(answer["id"], "perm-1");
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
    agent.expect("session/cancel").await;
    let deltas = follow(&mut subscription, |snapshot| {
        snapshot.pending.is_none() && snapshot.turn.phase == TurnPhase::Cancelling
    })
    .await;
    assert!(deltas.iter().any(|delta| matches!(
        &delta.change,
        Change::Pending(pending) if pending.state == InteractionState::Cancelled
    )));

    agent
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "late" } }))
        .await;
    agent
        .reply(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    follow(&mut subscription, idle).await;
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Cancelled)
    );
    assert!(
        subscription
            .snapshot
            .items
            .iter()
            .any(|item| item.summary == "late")
    );
}

#[tokio::test]
async fn agent_errors_and_timeouts_degrade_only_their_own_connection() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        request_timeout: Duration::from_millis(200),
        ..RuntimeConfig::default()
    });
    let (_, healthy_key, mut healthy) = session(&runtime).await;
    let (failing, mut agent) = attached(&runtime);

    let (result, ()) = tokio::join!(
        runtime.new_session(failing, Path::new("/project"), &[]),
        async {
            let initialize = agent.expect("initialize").await;
            agent
                .reply(
                    &initialize,
                    json!({ "protocolVersion": 1, "agentCapabilities": {} }),
                )
                .await;
            let new_session = agent.expect("session/new").await;
            agent
            .send(json!({ "jsonrpc": "2.0", "id": new_session["id"], "error": { "code": -32603, "message": "Internal error", "data": { "details": "boom" } } }))
            .await;
        }
    );
    assert_eq!(
        result,
        Err(AgentRuntimeError::Agent {
            message: "Internal error: boom".into()
        })
    );
    assert_eq!(
        runtime.connection_status(failing).unwrap().state,
        ConnectionState::Degraded
    );

    let (result, _) = tokio::join!(
        runtime.new_session(failing, Path::new("/project"), &[]),
        agent.expect("session/new")
    );
    assert_eq!(result, Err(AgentRuntimeError::Timeout));
    assert_eq!(
        runtime.connection_status(failing).unwrap().state,
        ConnectionState::Degraded
    );

    runtime
        .prompt(&healthy_key, &[PromptPart::text("still fine")])
        .unwrap();
    let prompt = healthy.expect("session/prompt").await;
    healthy
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    let mut subscription = runtime.subscribe(&healthy_key).unwrap();
    follow(&mut subscription, idle).await;
    assert_eq!(subscription.snapshot.connection, ConnectionState::Ready);

    let (result, ()) = tokio::join!(
        runtime.new_session(failing, Path::new("/project"), &[]),
        async {
            let new_session = agent.expect("session/new").await;
            agent
                .reply(&new_session, json!({ "sessionId": "s2" }))
                .await;
        }
    );
    assert!(result.is_ok(), "the next lifecycle boundary retries");
    assert_eq!(
        runtime.connection_status(failing).unwrap().state,
        ConnectionState::Ready
    );
}

#[tokio::test]
async fn auth_required_is_a_recovery_outcome_not_a_degraded_connection() {
    let runtime = AgentRuntime::default();
    let (connection, mut agent) = attached(&runtime);
    let (result, ()) = tokio::join!(
        runtime.new_session(connection, Path::new("/project"), &[]),
        async {
            let initialize = agent.expect("initialize").await;
            agent
                .reply(
                    &initialize,
                    json!({ "protocolVersion": 1, "agentCapabilities": {} }),
                )
                .await;
            let new_session = agent.expect("session/new").await;
            agent
            .send(json!({ "jsonrpc": "2.0", "id": new_session["id"], "error": { "code": -32000, "message": "Authentication required" } }))
            .await;
        }
    );
    assert_eq!(
        result,
        Err(AgentRuntimeError::AuthRequired {
            message: "Authentication required".into()
        })
    );
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Ready
    );
}

#[tokio::test]
async fn agent_exit_interrupts_the_turn_and_expires_the_pending_request() {
    let runtime = AgentRuntime::default();
    let (connection, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    agent.expect("session/prompt").await;
    agent
        .send(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": { "toolCallId": "t1" },
                "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }]
            }
        }))
        .await;
    follow(&mut subscription, |snapshot| snapshot.pending.is_some()).await;
    drop(agent);

    let deltas = follow(&mut subscription, idle).await;
    assert!(deltas.iter().any(|delta| matches!(
        &delta.change,
        Change::Pending(pending) if pending.state == InteractionState::Expired
    )));
    assert_eq!(subscription.snapshot.connection, ConnectionState::Closed);
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Interrupted)
    );
    assert!(
        subscription
            .snapshot
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Interrupted { .. }))
    );
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("again")]),
        Err(AgentRuntimeError::ConnectionClosed)
    );
}

#[tokio::test]
async fn a_diff_beyond_the_item_limit_is_too_large_and_client_methods_are_refused() {
    let runtime = AgentRuntime::default();
    let (_, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("big")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .send(json!({ "jsonrpc": "2.0", "id": 9, "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": "/etc/hosts" } }))
        .await;
    let refused = agent.recv().await;
    assert_eq!(refused["id"], 9);
    assert_eq!(refused["error"]["code"], -32601);

    let huge = "x".repeat(Retention::default().item_detail + 1);
    agent
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "big", "title": "Rewrite", "content": [{ "type": "diff", "path": "big.txt", "oldText": null, "newText": huge }] }))
        .await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;

    assert_eq!(
        runtime.detail(&key, "big"),
        DetailOutcome::Unavailable {
            reason: UnavailableReason::TooLarge
        }
    );
    assert!(matches!(
        runtime.detail(&key, "missing"),
        DetailOutcome::Error { .. }
    ));
}

#[tokio::test]
async fn long_live_text_keeps_its_head_and_follows_its_tail_but_an_agent_message_stays_whole() {
    let runtime = runtime_with(Retention {
        item_detail: 16,
        ..Retention::default()
    });
    let (_, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("log")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    let excerpt = |head: &str, omitted_chars: u64, tail: &str| DetailOutcome::Available {
        blocks: vec![DetailBlock::Excerpt {
            head: head.into(),
            omitted_chars,
            tail: tail.into(),
        }],
    };

    agent
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "log", "title": "Build", "status": "in_progress", "content": [{ "type": "content", "content": { "type": "text", "text": "0123456789abcdefXYZ" } }] }))
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot.items.iter().any(|item| item.id == "log")
    })
    .await;
    assert_eq!(
        runtime.detail(&key, "log"),
        excerpt("01234567", 3, "bcdefXYZ")
    );

    agent
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "log", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "0123456789abcdefXYZ-error" } }] }))
        .await;
    for chunk in ["0123456789", "abcdefXYZ", "-error"] {
        agent.update("s1", json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": chunk } })).await;
    }
    for chunk in ["0123456789", "abcdefXYZ", "-answer"] {
        agent.update("s1", agent_chunk(chunk)).await;
    }
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;

    assert_eq!(
        runtime.detail(&key, "log"),
        excerpt("01234567", 9, "YZ-error")
    );
    let item = |kind: fn(&ItemKind) -> bool| {
        subscription
            .snapshot
            .items
            .iter()
            .find(|item| kind(&item.kind))
            .unwrap()
            .clone()
    };
    let reasoning = item(|kind| matches!(kind, ItemKind::Reasoning));
    assert_eq!(reasoning.summary, "01234567");
    assert!(reasoning.has_detail);
    assert_eq!(
        runtime.detail(&key, &reasoning.id),
        excerpt("01234567", 9, "YZ-error")
    );
    // The text of an agent message is not shortened by the per-item bound.
    let message = item(|kind| matches!(kind, ItemKind::AgentMessage { .. }));
    assert_eq!(message.summary, "0123456789abcdefXYZ-answer");
    assert!(!message.has_detail);
    assert_eq!(
        runtime.detail(&key, &message.id),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "0123456789abcdefXYZ-answer".into()
            }]
        }
    );
}

#[tokio::test]
async fn a_replayed_agent_message_stays_whole_while_other_text_keeps_its_head_and_tail() {
    let runtime = runtime_with(Retention {
        item_detail: 16,
        ..Retention::default()
    });
    let answer = "0123456789abcdefXYZ-answer".repeat(400);
    let key = SessionKey::from_acp("scripted", "s1", false);
    let mut replay = vec![
        user_chunk("0123456789abcdefXYZ-question"),
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "0123456789abcdefXYZ-thought" } }),
        tool_call("t1", "0123456789abcdefXYZ-output"),
    ];
    replay.extend(
        answer
            .as_bytes()
            .chunks(1000)
            .map(|chunk| agent_chunk(std::str::from_utf8(chunk).unwrap())),
    );
    let _agent = reopened(&runtime, &launch(), &key, replay).await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    let excerpt = |tail: &str, omitted_chars: u64| DetailOutcome::Available {
        blocks: vec![DetailBlock::Excerpt {
            head: "01234567".into(),
            omitted_chars,
            tail: tail.into(),
        }],
    };
    let id = |kind: fn(&ItemKind) -> bool| {
        snapshot
            .items
            .iter()
            .find(|item| kind(&item.kind))
            .unwrap()
            .id
            .clone()
    };
    assert_eq!(
        runtime.detail(
            &key,
            &id(|kind| matches!(kind, ItemKind::UserMessage { .. }))
        ),
        excerpt("question", 12)
    );
    assert_eq!(
        runtime.detail(&key, &id(|kind| matches!(kind, ItemKind::Reasoning))),
        excerpt("-thought", 11)
    );
    assert_eq!(runtime.detail(&key, "t1"), excerpt("Z-output", 10));
    let message = snapshot
        .items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AgentMessage { .. }))
        .unwrap();
    assert!(message.has_detail);
    assert_eq!(
        runtime.detail(&key, &message.id),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text { text: answer }]
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_that_exits_during_initialize_reports_its_stderr_and_closes() {
    let runtime = AgentRuntime::default();
    let error = runtime
        .connect(AcpLaunch {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), "echo 'auth required' >&2; exit 3".into()],
            cwd: std::env::temp_dir(),
            ..launch()
        })
        .await
        .unwrap_err();
    let AgentRuntimeError::Initialize {
        connection,
        message,
    } = error
    else {
        panic!("expected an initialize failure, got {error:?}");
    };
    assert!(message.contains("auth required"), "{message}");
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_hung_agent_times_out_into_degraded_and_can_be_stopped() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        request_timeout: Duration::from_millis(200),
        ..RuntimeConfig::default()
    });
    let error = runtime
        .connect(AcpLaunch {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), "cat > /dev/null".into()],
            cwd: std::env::temp_dir(),
            ..launch()
        })
        .await
        .unwrap_err();
    let AgentRuntimeError::Initialize { connection, .. } = error else {
        panic!("expected an initialize failure, got {error:?}");
    };
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Degraded
    );
    runtime.close_connection(connection).await.unwrap();
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
}

fn permission(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "toolCall": { "toolCallId": "t1", "title": "Run npm test" },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
            ]
        }
    })
}

/// A Codex `request_user_input` as `codex-acp` sends it: keys out of
/// alphabetical order, a choice with an "other" note field.
fn question(id: Value) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"elicitation/create","params":{{"sessionId":"s1","toolCallId":"t2","mode":"form","message":"Codex needs your input to continue.","requestedSchema":{{"type":"object","properties":{{"target":{{"type":"string","title":"Which branch?","oneOf":[{{"const":"main","title":"main"}},{{"const":"dev","title":"dev","description":"Integration"}}]}},"target_note":{{"type":"string","title":"Additional answer or note","maxLength":20}},"force":{{"type":"boolean","title":"Force push?","default":false}}}},"required":["target","force"]}}}}}}"#
    )
}

async fn start_turn(
    runtime: &AgentRuntime,
) -> (SessionKey, ScriptedAgent, SessionSubscription, Value) {
    let (_, key, mut agent) = session(runtime).await;
    let subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    (key, agent, subscription, prompt)
}

/// Follows until a request is pending and the status shows it.
async fn until_pending(subscription: &mut SessionSubscription) -> PendingInteraction {
    follow(subscription, |snapshot| {
        snapshot.pending.is_some()
            && matches!(
                snapshot.turn.status.state,
                SessionState::RequiresAction { .. }
            )
    })
    .await;
    subscription.snapshot.pending.clone().unwrap()
}

fn option(id: &str) -> InteractionAnswer {
    InteractionAnswer::Option {
        option_id: id.into(),
    }
}

#[tokio::test]
async fn a_detached_client_can_rejoin_a_live_turn_and_its_pending_interaction() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let host = Arc::new(AgentSessionHost::new(
        runtime.clone(),
        AgentSetupHost::new(directory.path(), directory.path().to_path_buf()),
        tokio::runtime::Handle::current(),
    ));
    let turns = observed(&runtime);
    turns.release.add_permits(1);
    let (connection, key, mut agent) = session(&runtime).await;
    let subscribe = |client| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        host.subscribe(client, &key, move |message| sender.send(message).is_ok())
            .unwrap();
        receiver
    };
    let first_client = host.open_client();
    let mut first = subscribe(first_client);
    let mut other = subscribe(host.open_client());
    let turn_id = host
        .runtime()
        .prompt(&key, &[PromptPart::text("work")])
        .unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent.send(permission(json!("client-rejoin"))).await;

    async fn next_pending(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<ActivityMessage>,
    ) -> (String, u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let Some(ActivityMessage::Snapshot(mut snapshot)) = receiver.recv().await else {
                panic!("the snapshot comes first");
            };
            loop {
                if let Some(pending) = &snapshot.pending {
                    return (pending.id.clone(), snapshot.seq);
                }
                let Some(ActivityMessage::Delta(delta)) = receiver.recv().await else {
                    panic!("the next message is a delta");
                };
                assert!(snapshot.apply(&delta));
            }
        })
        .await
        .unwrap()
    }

    let (pending, seq) = next_pending(&mut first).await;
    assert_eq!(next_pending(&mut other).await, (pending.clone(), seq));
    host.release_client(first_client);
    assert!(matches!(
        host.subscribe(first_client, &key, |_| true),
        Err(AgentRuntimeError::ConnectionClosed)
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while first.recv().await.is_some() {}
    })
    .await
    .unwrap();

    let mut rejoined = subscribe(host.open_client());
    let Some(ActivityMessage::Snapshot(mut snapshot)) =
        tokio::time::timeout(Duration::from_secs(5), rejoined.recv())
            .await
            .unwrap()
    else {
        panic!("a returning client gets a fresh snapshot");
    };
    assert_eq!(snapshot.turn.turn_id.as_deref(), Some(turn_id.as_str()));
    assert_eq!(snapshot.pending.as_ref().unwrap().id, pending);
    assert!(snapshot.seq >= seq);
    assert!(matches!(
        host.runtime().writers().claim(
            &key,
            Writer::Pty,
            ExternalLiveness::Free,
            UnknownLiveness::Confirmed
        ),
        Err(WriterRefusal::WriterActive {
            writer: Writer::Acp
        })
    ));

    assert_eq!(
        host.runtime().answer(&key, &pending, option("allow")),
        Ok(AnswerOutcome::Accepted)
    );
    assert_eq!(
        host.runtime().answer(&key, &pending, option("reject")),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Answered)
        })
    );
    assert_eq!(agent.recv().await["id"], "client-rejoin");
    tokio::time::timeout(Duration::from_secs(5), async {
        while snapshot.pending.is_some() {
            let Some(ActivityMessage::Delta(delta)) = rejoined.recv().await else {
                panic!("the rejoined client still receives deltas");
            };
            assert!(snapshot.apply(&delta));
        }
    })
    .await
    .unwrap();

    let shutdown = tokio::spawn(async move { host.shutdown().await });
    agent.expect("session/cancel").await;
    agent
        .reply(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    shutdown.await.unwrap();
    turns.until(2).await;
    assert_eq!(
        turns.events(),
        [("began".into(), None), ("ended".into(), None)]
    );
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
}

#[tokio::test]
async fn a_permission_is_answered_once_and_later_answers_are_not_pending() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, prompt) = start_turn(&runtime).await;
    agent.send(permission(json!("perm-1"))).await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.kind, InteractionKind::Permission);
    assert_eq!(pending.title, "Run npm test");

    assert!(matches!(
        runtime.answer(&key, &pending.id, option("maybe")),
        Err(AgentRuntimeError::InvalidAnswer { .. })
    ));
    assert!(matches!(
        runtime.answer(&key, &pending.id, InteractionAnswer::Decline),
        Err(AgentRuntimeError::InvalidAnswer { .. })
    ));
    assert_eq!(
        runtime.answer(&key, "interaction:99", option("allow")),
        Ok(AnswerOutcome::NotPending { state: None })
    );
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.pending,
        Some(pending.clone()),
        "a refused answer leaves the request pending"
    );

    assert_eq!(
        runtime.answer(&key, &pending.id, option("allow")),
        Ok(AnswerOutcome::Accepted)
    );
    let answer = agent.recv().await;
    assert_eq!(answer["id"], "perm-1");
    assert_eq!(
        answer["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "allow" } })
    );
    let deltas = follow(&mut subscription, |snapshot| {
        snapshot.pending.is_none() && snapshot.turn.status.state == SessionState::Running
    })
    .await;
    assert!(deltas.iter().any(|delta| matches!(
        &delta.change,
        Change::Pending(resolved) if resolved.state == InteractionState::Answered
    )));

    // A repeat and a surface reloaded after the answer both see the outcome.
    let reloaded = runtime.subscribe(&key).unwrap();
    assert_eq!(reloaded.snapshot.pending, None);
    for _ in 0..2 {
        assert_eq!(
            runtime.answer(&key, &pending.id, option("reject")),
            Ok(AnswerOutcome::NotPending {
                state: Some(InteractionState::Answered)
            })
        );
    }

    // Nothing more reaches the agent: its next message is the turn end.
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;
    agent.send(permission(json!("perm-2"))).await;
    follow(&mut subscription, |snapshot| snapshot.pending.is_some()).await;
    let next = subscription.snapshot.pending.clone().unwrap();
    assert_ne!(next.id, pending.id, "ids are unique within the session");
}

#[tokio::test]
async fn a_question_form_keeps_the_agent_order_and_takes_valid_values_only() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _) = start_turn(&runtime).await;
    agent
        .output
        .write_all(format!("{}\n", question(json!(21))).as_bytes())
        .await
        .unwrap();
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.kind, InteractionKind::Question);
    assert_eq!(pending.title, "Codex needs your input to continue.");
    assert!(pending.options.is_empty());
    let ids: Vec<_> = pending
        .fields
        .iter()
        .map(|field| field.id.as_str())
        .collect();
    assert_eq!(ids, ["target", "target_note", "force"]);
    assert!(pending.fields[0].required && !pending.fields[1].required);
    assert_eq!(pending.fields[0].title, "Which branch?");
    let FieldInput::SingleChoice { options, .. } = &pending.fields[0].input else {
        panic!("expected a single choice");
    };
    assert_eq!(options[1].description.as_deref(), Some("Integration"));
    assert_eq!(
        pending.fields[2].input,
        FieldInput::Boolean {
            default: Some(false)
        }
    );
    assert_eq!(
        subscription.snapshot.turn.status.state,
        SessionState::RequiresAction {
            request: InteractionKind::Question
        }
    );

    let form = |values: Vec<(&str, FieldValue)>| InteractionAnswer::Form {
        values: values
            .into_iter()
            .map(|(id, value)| (id.to_string(), value))
            .collect(),
    };
    for invalid in [
        form(vec![("target", FieldValue::Text("main".into()))]),
        form(vec![
            ("target", FieldValue::Text("prod".into())),
            ("force", FieldValue::Boolean(true)),
        ]),
        form(vec![
            ("target", FieldValue::Text("main".into())),
            ("force", FieldValue::Text("yes".into())),
        ]),
        option("main"),
    ] {
        assert!(
            matches!(
                runtime.answer(&key, &pending.id, invalid),
                Err(AgentRuntimeError::InvalidAnswer { .. })
            ),
            "invalid answers are refused"
        );
    }
    assert_eq!(
        runtime.answer(
            &key,
            &pending.id,
            form(vec![
                ("target", FieldValue::Text("dev".into())),
                ("target_note", FieldValue::Text("after review".into())),
                ("force", FieldValue::Boolean(false)),
            ])
        ),
        Ok(AnswerOutcome::Accepted)
    );
    let answer = agent.recv().await;
    assert_eq!(answer["id"], 21);
    assert_eq!(
        answer["result"],
        json!({
            "action": "accept",
            "content": { "target": "dev", "target_note": "after review", "force": false }
        })
    );
    assert_eq!(
        runtime.answer(&key, &pending.id, InteractionAnswer::Decline),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Answered)
        })
    );
}

#[tokio::test]
async fn a_declined_question_answers_decline() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _) = start_turn(&runtime).await;
    agent
        .output
        .write_all(format!("{}\n", question(json!(3))).as_bytes())
        .await
        .unwrap();
    let pending = until_pending(&mut subscription).await;
    assert_eq!(
        runtime.answer(&key, &pending.id, InteractionAnswer::Decline),
        Ok(AnswerOutcome::Accepted)
    );
    assert_eq!(agent.recv().await["result"], json!({ "action": "decline" }));
}

#[tokio::test]
async fn cancel_answers_a_pending_question_cancel_and_later_answers_are_not_pending() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, prompt) = start_turn(&runtime).await;
    agent
        .output
        .write_all(format!("{}\n", question(json!("q-1"))).as_bytes())
        .await
        .unwrap();
    let pending = until_pending(&mut subscription).await;

    runtime.cancel(&key).unwrap();
    let answer = agent.recv().await;
    assert_eq!(answer["id"], "q-1");
    assert_eq!(answer["result"], json!({ "action": "cancel" }));
    agent.expect("session/cancel").await;
    assert_eq!(
        runtime.answer(&key, &pending.id, InteractionAnswer::Decline),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Cancelled)
        })
    );
    agent
        .reply(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    follow(&mut subscription, idle).await;
    assert_eq!(
        runtime.answer(&key, &pending.id, InteractionAnswer::Decline),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Cancelled)
        })
    );
}

#[tokio::test]
async fn a_lost_connection_expires_the_pending_request_for_later_answers() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _) = start_turn(&runtime).await;
    agent.send(permission(json!(5))).await;
    let pending = until_pending(&mut subscription).await;
    drop(agent);
    follow(&mut subscription, idle).await;
    assert_eq!(
        runtime.answer(&key, &pending.id, option("allow")),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Expired)
        })
    );
}

#[tokio::test]
async fn questions_the_model_does_not_express_are_cancelled_with_a_diagnostic() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _) = start_turn(&runtime).await;
    let requests = [
        json!({ "sessionId": "s1", "mode": "url", "message": "Sign in", "url": "https://example.com", "elicitationId": "e1" }),
        json!({ "sessionId": "s1", "mode": "form", "message": "Pick", "requestedSchema": { "type": "object", "properties": { "x": { "type": "_custom" } } } }),
        json!({ "sessionId": "s1", "mode": "form", "message": "Pick", "requestedSchema": { "type": "object", "properties": { "x": { "type": "array", "items": { "type": "_custom" } } } } }),
        json!({ "requestId": 1, "mode": "form", "message": "Pick", "requestedSchema": { "type": "object", "properties": {} } }),
        json!({ "sessionId": "other", "mode": "form", "message": "Pick", "requestedSchema": { "type": "object", "properties": {} } }),
    ];
    for (index, params) in requests.into_iter().enumerate() {
        agent
            .send(json!({ "jsonrpc": "2.0", "id": index, "method": "elicitation/create", "params": params }))
            .await;
        let answer = agent.recv().await;
        assert_eq!(answer["id"], index);
        assert_eq!(answer["result"], json!({ "action": "cancel" }));
    }
    let diagnostics = follow(&mut subscription, |snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::Generic { .. }))
            .count()
            == 3
    })
    .await;
    assert!(diagnostics.iter().any(|delta| matches!(
        &delta.change,
        Change::Item(item) if item.kind == ItemKind::Generic { label: "url question".into() }
    )));
    assert!(runtime.subscribe(&key).unwrap().snapshot.pending.is_none());
}

#[tokio::test]
async fn a_second_concurrent_request_is_cancelled_by_its_own_kind() {
    let runtime = AgentRuntime::default();
    let (_, mut agent, mut subscription, _) = start_turn(&runtime).await;
    agent.send(permission(json!(1))).await;
    until_pending(&mut subscription).await;
    agent
        .output
        .write_all(format!("{}\n", question(json!(2))).as_bytes())
        .await
        .unwrap();
    let answer = agent.recv().await;
    assert_eq!(answer["id"], 2);
    assert_eq!(answer["result"], json!({ "action": "cancel" }));
    assert_eq!(
        subscription.snapshot.pending.as_ref().unwrap().kind,
        InteractionKind::Permission
    );
}

#[tokio::test]
async fn a_new_session_holds_the_acp_writer_until_its_connection_closes() {
    let runtime = AgentRuntime::default();
    let writers = runtime.writers();
    let (_connection, key, agent) = session(&runtime).await;
    assert_eq!(writers.writer(&key), Some(Writer::Acp));
    assert_eq!(
        writers
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Unknown,
                UnknownLiveness::NotConfirmed
            )
            .err(),
        Some(WriterRefusal::WriterActive {
            writer: Writer::Acp
        })
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    assert_eq!(subscription.snapshot.writer, WriterState::Acp);

    drop(agent);
    follow(&mut subscription, |snapshot| {
        snapshot.writer == WriterState::None
    })
    .await;
    assert_eq!(writers.writer(&key), None);
}

async fn confirm_session_writer(
    runtime: &AgentRuntime,
    id: ConnectionId,
    key: &SessionKey,
    agent: &mut ScriptedAgent,
) -> SessionWriterWitness {
    let mut subscription = runtime.watch(key).unwrap();
    runtime.prompt(key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    let witness = runtime.observe_session_writer(id, key).unwrap();
    assert!(runtime.is_current_session_writer(&witness, id, key));
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;
    assert!(runtime.is_current_session_writer(&witness, id, key));
    witness
}

#[tokio::test]
async fn session_writer_witness_distinguishes_catalogue_drafts_and_two_sessions_on_one_connection()
{
    let runtime = AgentRuntime::default();
    let launch = AcpLaunch {
        lists_catalog: true,
        draft_session: DraftSession::Traceless,
        ..launch()
    };
    let (id, mut agent) = attached_with(&runtime, &launch);
    let first = SessionKey::from_acp("scripted", "s1", false);
    assert!(runtime.observe_session_writer(id, &first).is_none());
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "loadSession": true, "sessionCapabilities": { "list": {} } }))
            .await;
        let list = agent.expect("session/list").await;
        agent
            .reply(
                &list,
                json!({ "sessions": [listed_entry("s1", "/project")] }),
            )
            .await;
    });
    assert_eq!(list.unwrap().sessions[0].key, first);
    assert!(runtime.observe_session_writer(id, &first).is_none());

    let (draft, ()) = tokio::join!(
        runtime.new_draft_session(id, Path::new("/project")),
        async {
            let new = agent.expect("session/new").await;
            agent.reply(&new, json!({ "sessionId": "s1" })).await;
        }
    );
    assert_eq!(draft.unwrap(), first);
    assert_eq!(runtime.writers().writer(&first), Some(Writer::Acp));
    assert!(runtime.observe_session_writer(id, &first).is_none());
    let first_witness = confirm_session_writer(&runtime, id, &first, &mut agent).await;

    let (second, ()) = tokio::join!(runtime.new_session(id, Path::new("/project"), &[]), async {
        let new = agent.expect("session/new").await;
        agent.reply(&new, json!({ "sessionId": "s2" })).await;
    });
    let second = second.unwrap();
    assert!(runtime.observe_session_writer(id, &second).is_none());
    let second_witness = confirm_session_writer(&runtime, id, &second, &mut agent).await;
    assert!(runtime.is_current_session_writer(&first_witness, id, &first));
    assert!(runtime.is_current_session_writer(&second_witness, id, &second));
    assert!(!runtime.is_current_session_writer(&first_witness, id, &second));
    assert!(!runtime.is_current_session_writer(&second_witness, id, &first));

    // A failure of a catalogue read is not release of either writer; the
    // binding observation does not turn degraded into ready authority.
    let (result, ()) = tokio::join!(runtime.list_sessions(id), async {
        let list = agent.expect("session/list").await;
        agent
            .send(json!({
                "jsonrpc": "2.0", "id": list["id"],
                "error": { "code": -32603, "message": "Internal error" }
            }))
            .await;
    });
    assert!(result.is_err());
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Degraded
    );
    assert!(runtime.is_current_session_writer(&first_witness, id, &first));
    assert!(runtime.is_current_session_writer(&second_witness, id, &second));

    let (other_id, _other_agent) = attached(&runtime);
    assert!(runtime.observe_session_writer(other_id, &first).is_none());
    assert!(!runtime.is_current_session_writer(&first_witness, other_id, &first));
    runtime.close_connection(id).await.unwrap();
    assert!(runtime.observe_session_writer(id, &first).is_none());
    assert!(!runtime.is_current_session_writer(&first_witness, id, &first));
    assert!(!runtime.is_current_session_writer(&second_witness, id, &second));
}

#[tokio::test]
async fn session_writer_witness_rejects_read_history_and_retired_generations_after_reopen() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let (read, ()) = tokio::join!(
        runtime.read_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            false
        ),
        async {
            agent
                .initialize(json!({ "loadSession": true, "sessionCapabilities": { "close": {} } }))
                .await;
            let load = agent.expect("session/load").await;
            assert!(runtime.observe_session_writer(id, &key).is_none());
            agent.update("s1", user_chunk("History")).await;
            agent.reply(&load, json!({})).await;
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    read.unwrap();
    assert!(runtime.observe_session_writer(id, &key).is_none());

    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[]
        ),
        async {
            let load = agent.expect("session/load").await;
            // The writer slot is already taken, but the canonical opened
            // object has not replaced the read projection yet.
            assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
            assert!(runtime.observe_session_writer(id, &key).is_none());
            agent.reply(&load, json!({})).await;
        }
    );
    opened.unwrap();
    let first = runtime.observe_session_writer(id, &key).unwrap();
    let first_copy = first.clone();
    assert!(runtime.is_current_session_writer(&first_copy, id, &key));

    let (released, ()) = tokio::join!(runtime.release_session(&key), async {
        let close = agent.expect("session/close").await;
        agent.reply(&close, json!({})).await;
    });
    released.unwrap();
    assert!(!runtime.is_current_session_writer(&first, id, &key));
    assert!(runtime.observe_session_writer(id, &key).is_none());
    {
        let _pty = runtime
            .writers()
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .unwrap();
        assert!(runtime.observe_session_writer(id, &key).is_none());
        assert!(!runtime.is_current_session_writer(&first_copy, id, &key));
    }

    let (reopened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[]
        ),
        async {
            let load = agent.expect("session/load").await;
            agent.reply(&load, json!({})).await;
        }
    );
    reopened.unwrap();
    let same_connection = runtime.observe_session_writer(id, &key).unwrap();
    assert!(runtime.is_current_session_writer(&same_connection, id, &key));
    assert!(!runtime.is_current_session_writer(&first_copy, id, &key));

    runtime.close_connection(id).await.unwrap();
    let (next_id, mut next) = attached_with(&runtime, &reading(None));
    let (reopened, ()) = tokio::join!(
        runtime.open_session(
            next_id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[]
        ),
        async {
            next.initialize(json!({ "loadSession": true })).await;
            let load = next.expect("session/load").await;
            next.reply(&load, json!({})).await;
        }
    );
    reopened.unwrap();
    let new_connection = runtime.observe_session_writer(next_id, &key).unwrap();
    assert!(runtime.is_current_session_writer(&new_connection, next_id, &key));
    assert!(!runtime.is_current_session_writer(&same_connection, id, &key));
    assert!(!runtime.is_current_session_writer(&same_connection, next_id, &key));
    assert!(runtime.observe_session_writer(id, &key).is_none());
}

#[tokio::test]
async fn session_writer_witness_is_weak_runtime_bound_and_rebinding_does_not_revive_it() {
    let original = AgentRuntime::default();
    let (id, key, mut agent) = session(&original).await;
    let witness = confirm_session_writer(&original, id, &key, &mut agent).await;
    let live_session = original.session(&key).unwrap();
    let connection = original.connection(id).unwrap();
    let counts = (
        Arc::strong_count(&original.inner),
        Arc::strong_count(&live_session),
        Arc::strong_count(&connection),
        connection.holds.load(Ordering::SeqCst),
    );
    let later_observation = original.observe_session_writer(id, &key).unwrap();
    let copy = witness.clone();
    assert_eq!(
        counts,
        (
            Arc::strong_count(&original.inner),
            Arc::strong_count(&live_session),
            Arc::strong_count(&connection),
            connection.holds.load(Ordering::SeqCst),
        )
    );
    // Rebinding the same claim generation back to this canonical key does
    // not restore its prior binding, even while both runtime objects stay.
    {
        let mut writer = live_session.writer.lock().unwrap();
        let claim = writer.as_mut().unwrap();
        claim
            .bind(&SessionKey::from_acp("scripted", "other", false))
            .unwrap();
        assert!(!original.inner.writers.is_current_witness(
            &copy.claim,
            &WriterTarget::Session(key.clone()),
            Writer::Acp
        ));
        claim.bind(&key).unwrap();
    }
    assert!(!original.is_current_session_writer(&witness, id, &key));
    assert!(!original.is_current_session_writer(&later_observation, id, &key));
    let current = original.observe_session_writer(id, &key).unwrap();
    assert!(original.is_current_session_writer(&current, id, &key));

    let replacement = AgentRuntime::default();
    let (new_id, new_key, mut new_agent) = session(&replacement).await;
    assert_eq!((new_id, &new_key), (id, &key));
    let replacement_witness =
        confirm_session_writer(&replacement, new_id, &new_key, &mut new_agent).await;
    assert!(!replacement.is_current_session_writer(&current, new_id, &new_key));
    assert!(!original.is_current_session_writer(&replacement_witness, id, &key));

    original.close_connection(id).await.unwrap();
    drop(live_session);
    drop(connection);
    drop(agent);
    drop(original);
    assert!(current.runtime.upgrade().is_none());
    assert!(!replacement.is_current_session_writer(&current, new_id, &new_key));
    assert!(replacement.is_current_session_writer(&replacement_witness, new_id, &new_key));
}

#[tokio::test]
async fn session_writer_witness_refuses_a_claim_from_another_registry() {
    let runtime = AgentRuntime::default();
    let foreign = WriterRegistry::default();
    let claim = foreign.claim_launch("foreign", Writer::Acp).unwrap();
    let values = LaunchValues::default();
    let (id, mut agent) = attached(&runtime);
    let (launched, ()) = tokio::join!(
        runtime.new_launch_session(id, Path::new("/project"), &values, claim),
        agent.open_session()
    );
    let key = launched.unwrap();
    let mut subscription = runtime.watch(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;
    assert_eq!(foreign.writer(&key), Some(Writer::Acp));
    assert_eq!(runtime.writers().writer(&key), None);
    assert!(runtime.observe_session_writer(id, &key).is_none());
}

#[tokio::test]
async fn acp_does_not_take_a_session_a_managed_pty_writes() {
    let runtime = AgentRuntime::default();
    let native = SessionKey::from_acp("scripted", "s1", true);
    let _pty = runtime
        .writers()
        .claim(
            &native,
            Writer::Pty,
            ExternalLiveness::Unknown,
            UnknownLiveness::NotConfirmed,
        )
        .unwrap();
    let (id, mut agent) = attached_with(
        &runtime,
        &AcpLaunch {
            acp_id_is_native: true,
            ..launch()
        },
    );
    let (created, ()) = tokio::join!(
        runtime.new_session(id, Path::new("/project"), &[]),
        agent.open_session()
    );
    assert_eq!(
        created,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::WriterActive {
                writer: Writer::Pty
            }
        })
    );
    assert!(runtime.subscribe(&native).is_err());
    assert_eq!(runtime.writers().writer(&native), Some(Writer::Pty));
}

#[tokio::test]
async fn releasing_a_session_between_turns_closes_it_and_frees_its_writer() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session_declaring(
            json!({ "loadSession": true, "sessionCapabilities": { "close": {} } })
        )
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(
        runtime.release_session(&key).await,
        Err(AgentRuntimeError::TurnActive)
    );
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;

    let (released, ()) = tokio::join!(runtime.release_session(&key), async {
        let close = agent.expect("session/close").await;
        assert_eq!(close["params"]["sessionId"], "s1");
        agent.reply(&close, json!({})).await;
    });
    released.unwrap();
    follow(&mut subscription, |snapshot| {
        snapshot.writer == WriterState::None
    })
    .await;
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::EndTurn)
    );
    assert!(runtime.sessions().is_empty());
    assert!(
        runtime
            .writers()
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Unknown,
                UnknownLiveness::NotConfirmed
            )
            .is_ok()
    );

    // Nothing is left to release.
    runtime.release_session(&key).await.unwrap();
    agent.silent().await;
}

#[tokio::test]
async fn a_refused_opening_leaves_the_connection_to_the_next_session() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(
        &runtime,
        &AcpLaunch {
            session_per_connection: true,
            draft_session: Default::default(),
            ..launch()
        },
    );
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        agent.initialize(json!({ "loadSession": true }))
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::ConfirmationRequired
        })
    );
    let (created, ()) = tokio::join!(runtime.new_session(id, Path::new("/project"), &[]), async {
        let new_session = agent.expect("session/new").await;
        agent
            .reply(&new_session, json!({ "sessionId": "s1" }))
            .await;
    });
    created.unwrap();
}

#[tokio::test]
async fn leaving_the_surface_does_not_stop_the_turn() {
    let runtime = AgentRuntime::default();
    let (_connection, key, mut agent) = session(&runtime).await;
    let subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    drop(subscription);

    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    let mut again = runtime.subscribe(&key).unwrap();
    follow(&mut again, idle).await;
    assert_eq!(again.snapshot.turn.last_outcome, Some(StopReason::EndTurn));
    assert_eq!(again.snapshot.writer, WriterState::Acp);
}

#[tokio::test]
async fn shutdown_cancels_live_turns_then_closes_sessions_then_ends_the_agent() {
    let runtime = AgentRuntime::default();
    let (connection, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(connection, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session_declaring(json!({ "sessionCapabilities": { "close": {} } }))
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;

    let agent_side = async {
        agent.expect("session/cancel").await;
        agent
            .reply(&prompt, json!({ "stopReason": "cancelled" }))
            .await;
        let close = agent.expect("session/close").await;
        assert_eq!(close["params"]["sessionId"], "s1");
        agent.reply(&close, json!({})).await;
        agent
    };
    let ((), _agent) = tokio::join!(runtime.shutdown(), agent_side);

    follow(&mut subscription, |snapshot| {
        snapshot.connection == ConnectionState::Closed
    })
    .await;
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Cancelled)
    );
    assert_eq!(subscription.snapshot.writer, WriterState::None);
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
}

#[tokio::test]
async fn shutdown_stops_waiting_for_an_agent_that_ignores_cancel_at_its_budget() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        shutdown_budget: Duration::from_millis(200),
        ..RuntimeConfig::default()
    });
    let (_connection, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    agent.expect("session/prompt").await;

    let started = std::time::Instant::now();
    runtime.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(2));
    agent.expect("session/cancel").await;
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.writer == WriterState::None
    })
    .await;
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Interrupted)
    );
    assert_eq!(subscription.snapshot.writer, WriterState::None);
}

fn user_chunk(text: &str) -> Value {
    json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": text } })
}

fn agent_chunk(text: &str) -> Value {
    json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })
}

fn tool_call(id: &str, output: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": "Read file",
        "kind": "read",
        "status": "completed",
        "content": [{ "type": "content", "content": { "type": "text", "text": output } }]
    })
}

fn runtime_with(retention: Retention) -> AgentRuntime {
    AgentRuntime::new(RuntimeConfig {
        retention,
        ..RuntimeConfig::default()
    })
}

fn agent_launch(agent: &str) -> AcpLaunch {
    AcpLaunch {
        agent: agent.into(),
        ..launch()
    }
}

/// Opens `key` on a new connection of `launch`; the agent answers
/// `session/load` after replaying `replay`.
async fn reopened(
    runtime: &AgentRuntime,
    launch: &AcpLaunch,
    key: &SessionKey,
    replay: Vec<Value>,
) -> ScriptedAgent {
    let (id, mut agent) = attached_with(runtime, launch);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent
                .initialize(json!({ "loadSession": true, "sessionCapabilities": { "close": {} } }))
                .await;
            let load = agent.expect("session/load").await;
            assert_eq!(load["params"]["sessionId"], key.session_id.as_str());
            assert_eq!(load["params"]["cwd"], "/project");
            for update in replay {
                agent.update(&key.session_id, update).await;
            }
            agent.reply(&load, json!({})).await;
        }
    );
    opened.unwrap();
    agent
}

fn turn_of(snapshot: &SessionSnapshot, id: &str) -> Option<String> {
    snapshot
        .items
        .iter()
        .find(|item| item.id == id)
        .and_then(|item| item.turn_id.clone())
}

async fn released(runtime: &AgentRuntime, key: &SessionKey) {
    for _ in 0..500 {
        if runtime.subscribe(key).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the session is released");
}

#[tokio::test]
async fn a_session_reopened_after_reconnect_is_restored_from_its_replay_without_a_prompt() {
    let runtime = AgentRuntime::default();
    let (_first, key, agent) = session(&runtime).await;
    let mut before = runtime.subscribe(&key).unwrap();
    drop(agent);
    follow(&mut before, |snapshot| {
        snapshot.connection == ConnectionState::Closed
    })
    .await;
    drop(before);

    let mut agent = reopened(
        &runtime,
        &launch(),
        &key,
        vec![
            user_chunk("Read the plan"),
            agent_chunk("Reading"),
            tool_call("t1", "plan body"),
            agent_chunk("Done"),
            user_chunk("Thanks"),
            agent_chunk("You are welcome"),
        ],
    )
    .await;
    agent.silent().await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.connection, ConnectionState::Ready);
    assert_eq!(snapshot.writer, WriterState::Acp);
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert_eq!(
        snapshot.history,
        HistoryState {
            source: HistorySource::Replay,
            available: true,
            truncated_items: None,
            truncated_turns: None
        }
    );
    assert_eq!(snapshot.turn.phase, TurnPhase::None);
    let kinds: Vec<_> = snapshot
        .items
        .iter()
        .map(|item| {
            (
                item.kind.clone(),
                item.turn_id.clone().unwrap(),
                item.summary.clone(),
            )
        })
        .collect();
    let replay = |turn: &str| turn.to_string();
    assert_eq!(
        kinds,
        vec![
            (
                ItemKind::UserMessage {
                    segments: Vec::new()
                },
                replay("replay:1"),
                "Read the plan".into()
            ),
            (
                ItemKind::AgentMessage { media: Vec::new() },
                replay("replay:1"),
                "Reading".into()
            ),
            (
                ItemKind::ToolCall {
                    tool: crate::activity::ToolKind::Read,
                    media: Vec::new(),
                    locations: Vec::new(),
                    mcp_calls: Vec::new(),
                },
                replay("replay:1"),
                "Read file".into()
            ),
            (
                ItemKind::AgentMessage { media: Vec::new() },
                replay("replay:1"),
                "Done".into()
            ),
            (
                ItemKind::UserMessage {
                    segments: Vec::new()
                },
                replay("replay:2"),
                "Thanks".into()
            ),
            (
                ItemKind::AgentMessage { media: Vec::new() },
                replay("replay:2"),
                "You are welcome".into()
            ),
        ]
    );
    assert_eq!(
        runtime.detail(&key, "t1"),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "plan body".into()
            }]
        }
    );

    // The reopened session continues the same native session.
    let turn = runtime.prompt(&key, &[PromptPart::text("Next")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(prompt["params"]["sessionId"], "s1");
    agent.update("s1", agent_chunk("Live")).await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    follow(&mut subscription, |snapshot| {
        snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
            && snapshot.turn.phase == TurnPhase::None
    })
    .await;
    let live = subscription.snapshot.items.last().unwrap();
    assert_eq!(live.turn_id.as_deref(), Some(turn.as_str()));
}

#[tokio::test]
async fn a_resume_only_agent_continues_the_session_without_history() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "resume": {} } }))
                .await;
            let resume = agent.expect("session/resume").await;
            assert_eq!(resume["params"]["sessionId"], "s7");
            agent.reply(&resume, json!({})).await;
        }
    );
    opened.unwrap();
    agent.silent().await;
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        snapshot.history,
        HistoryState {
            source: HistorySource::None,
            available: false,
            truncated_items: None,
            truncated_turns: None
        }
    );
    assert!(snapshot.items.is_empty());
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
}

#[tokio::test]
async fn opening_is_refused_without_load_or_resume_and_without_a_free_writer() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        agent.initialize(json!({}))
    );
    assert_eq!(opened, Err(AgentRuntimeError::OpenUnsupported));

    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        agent.initialize(json!({ "loadSession": true }))
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::ConfirmationRequired
        })
    );
    agent.silent().await;
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(runtime.writers().writer(&key), None);

    let other = SessionKey::from_acp("another", "s7", false);
    assert_eq!(
        runtime
            .open_session(
                id,
                &other,
                Path::new("/project"),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await,
        Err(AgentRuntimeError::SessionNotFound)
    );
}

#[tokio::test]
async fn a_failed_load_leaves_no_session_and_frees_the_writer() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "gone", false);
    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.update("gone", user_chunk("partial")).await;
            agent
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": load["id"],
                    "error": { "code": -32002, "message": "Resource not found" }
                }))
                .await;
        }
    );
    assert!(matches!(opened, Err(AgentRuntimeError::Agent { .. })));
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(runtime.inner.detail_bytes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_large_replay_keeps_the_newest_whole_turns_and_marks_the_truncation() {
    let runtime = runtime_with(Retention {
        session_items: 10,
        item_detail: 1024,
        ..Retention::default()
    });
    let mut replay = Vec::new();
    for turn in 1..=500 {
        replay.push(user_chunk(&format!("question {turn}")));
        replay.push(agent_chunk(&format!("answer {turn}")));
        replay.push(tool_call(&format!("t{turn}"), &"o".repeat(100)));
    }
    replay.push(tool_call("huge", &"x".repeat(2048)));
    let key = SessionKey::from_acp("scripted", "big", false);
    let _agent = reopened(&runtime, &launch(), &key, replay).await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert!(snapshot.items.len() <= 10, "{} items", snapshot.items.len());
    let kept = snapshot.items.len() as u64;
    assert_eq!(snapshot.history.truncated_items, Some(1501 - kept));
    assert_eq!(snapshot.history.source, HistorySource::Replay);
    // Only whole turns are evicted: every kept turn has all its items.
    let turns: std::collections::BTreeSet<_> = snapshot
        .items
        .iter()
        .map(|item| item.turn_id.clone().unwrap())
        .collect();
    for turn in &turns {
        let count = snapshot
            .items
            .iter()
            .filter(|item| item.turn_id.as_ref() == Some(turn))
            .count();
        let expected = if turn == "replay:500" { 4 } else { 3 };
        assert_eq!(count, expected, "turn {turn}");
    }
    assert_eq!(turn_of(&snapshot, "huge").as_deref(), Some("replay:500"));
    assert_eq!(
        snapshot.history.truncated_turns,
        Some(500 - turns.len() as u64)
    );
    assert_eq!(
        runtime.detail(&key, "huge"),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Excerpt {
                head: "x".repeat(512),
                omitted_chars: 1024,
                tail: "x".repeat(512),
            }]
        }
    );
    assert!(matches!(
        runtime.detail(&key, "t1"),
        DetailOutcome::Error { .. }
    ));
    // Evicted items no longer hold detail.
    let held = runtime.inner.detail_bytes.load(Ordering::Relaxed);
    assert!(held <= 1024 + 10 * 100, "{held} detail bytes held");
}

#[tokio::test]
async fn other_sessions_answer_while_a_replay_streams() {
    let runtime = AgentRuntime::default();
    let (_connection, other, _other_agent) = session(&runtime).await;
    let key = SessionKey::from_acp("big", "b1", false);
    let (id, mut agent) = attached_with(&runtime, &agent_launch("big"));
    let open = tokio::spawn({
        let runtime = runtime.clone();
        let key = key.clone();
        async move {
            runtime
                .open_session(
                    id,
                    &key,
                    Path::new("/project"),
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed,
                    &[],
                )
                .await
        }
    });
    agent.initialize(json!({ "loadSession": true })).await;
    let load = agent.expect("session/load").await;
    for turn in 0..2_000 {
        agent.update("b1", user_chunk(&format!("q{turn}"))).await;
        agent.update("b1", agent_chunk(&"a".repeat(512))).await;
    }
    // Mid-replay: the other session and the connection answer at once,
    // and the replaying session is not served before it is complete.
    let started = std::time::Instant::now();
    assert!(runtime.subscribe(&other).is_ok());
    assert!(runtime.connection_status(id).is_some());
    assert!(runtime.subscribe(&key).is_err());
    assert!(started.elapsed() < Duration::from_millis(50));

    agent.reply(&load, json!({})).await;
    open.await.unwrap().unwrap();
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.items.len(), 2_000);
    assert_eq!(snapshot.history.truncated_items, Some(2_000));
    assert_eq!(snapshot.history.truncated_turns, Some(1_000));
}

#[tokio::test]
async fn live_turns_past_the_bound_evict_the_oldest_turn_for_subscribers_too() {
    let runtime = runtime_with(Retention {
        session_items: 4,
        ..Retention::default()
    });
    let (_connection, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    let mut turns = Vec::new();
    for text in ["first", "second"] {
        let turn = runtime.prompt(&key, &[PromptPart::text(text)]).unwrap();
        let prompt = agent.expect("session/prompt").await;
        agent.update("s1", agent_chunk("ok")).await;
        agent
            .reply(&prompt, json!({ "stopReason": "end_turn" }))
            .await;
        follow(&mut subscription, |snapshot| {
            snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
                && snapshot.turn.phase == TurnPhase::None
        })
        .await;
        turns.push(turn);
    }
    let fresh = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        subscription.snapshot, fresh,
        "snapshot + deltas = runtime state"
    );
    assert_eq!(fresh.history.truncated_items, Some(3));
    assert_eq!(fresh.history.truncated_turns, Some(1));
    assert!(
        fresh
            .items
            .iter()
            .all(|item| item.turn_id.as_ref() == Some(&turns[1]))
    );
}

#[tokio::test]
async fn the_truncation_counts_whole_turns_and_not_items_outside_a_turn() {
    let runtime = runtime_with(Retention {
        session_items: 2,
        ..Retention::default()
    });
    let (_connection, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    agent.update("s1", agent_chunk("between turns")).await;
    follow(&mut subscription, |snapshot| snapshot.items.len() == 1).await;
    assert_eq!(subscription.snapshot.items[0].turn_id, None);
    for text in ["first", "second"] {
        let turn = runtime.prompt(&key, &[PromptPart::text(text)]).unwrap();
        let prompt = agent.expect("session/prompt").await;
        agent.update("s1", agent_chunk("ok")).await;
        agent
            .reply(&prompt, json!({ "stopReason": "end_turn" }))
            .await;
        follow(&mut subscription, |snapshot| {
            snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
                && snapshot.turn.phase == TurnPhase::None
        })
        .await;
    }
    let fresh = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(subscription.snapshot, fresh);
    // The item outside a turn and the first turn's message, reply and outcome.
    assert_eq!(fresh.history.truncated_items, Some(4));
    assert_eq!(fresh.history.truncated_turns, Some(1));
}

#[tokio::test]
async fn the_process_detail_bound_releases_the_least_recently_opened_session_first() {
    let runtime = runtime_with(Retention {
        process_detail: 2_500,
        ..Retention::default()
    });
    let older = SessionKey::from_acp("a", "s1", false);
    let _a = reopened(
        &runtime,
        &agent_launch("a"),
        &older,
        vec![
            user_chunk("q1"),
            tool_call("t1", &"1".repeat(1000)),
            user_chunk("q2"),
            tool_call("t2", &"2".repeat(1000)),
        ],
    )
    .await;
    let newer = SessionKey::from_acp("b", "s1", false);
    let _b = reopened(
        &runtime,
        &agent_launch("b"),
        &newer,
        vec![user_chunk("q"), tool_call("t1", &"3".repeat(1000))],
    )
    .await;

    assert_eq!(
        runtime.detail(&older, "t1"),
        DetailOutcome::Unavailable {
            reason: UnavailableReason::Released
        }
    );
    assert!(matches!(
        runtime.detail(&older, "t2"),
        DetailOutcome::Available { .. }
    ));
    assert!(matches!(
        runtime.detail(&newer, "t1"),
        DetailOutcome::Available { .. }
    ));
    let older_items = runtime.subscribe(&older).unwrap().snapshot.items;
    let t1 = older_items.iter().find(|item| item.id == "t1").unwrap();
    assert_eq!(t1.summary, "Read file", "the summary stays");
    assert!(runtime.inner.detail_bytes.load(Ordering::Relaxed) <= 2_500);
}

#[tokio::test]
async fn the_process_detail_bound_releases_other_detail_and_keeps_agent_messages() {
    let runtime = runtime_with(Retention {
        process_detail: 10_000,
        ..Retention::default()
    });
    let answer = "a".repeat(5_000);
    let older = SessionKey::from_acp("a", "s1", false);
    let _a = reopened(
        &runtime,
        &agent_launch("a"),
        &older,
        vec![
            user_chunk("q1"),
            agent_chunk(&answer),
            tool_call("t1", &"1".repeat(3_000)),
            user_chunk("q2"),
            tool_call("t2", &"2".repeat(3_000)),
        ],
    )
    .await;
    let released = DetailOutcome::Unavailable {
        reason: UnavailableReason::Released,
    };
    let message = runtime
        .subscribe(&older)
        .unwrap()
        .snapshot
        .items
        .into_iter()
        .find(|item| matches!(item.kind, ItemKind::AgentMessage { .. }))
        .unwrap();
    assert!(message.has_detail);
    let whole = DetailOutcome::Available {
        blocks: vec![DetailBlock::Text {
            text: answer.clone(),
        }],
    };
    // The past turn's tool call is released in place of its agent message.
    assert_eq!(runtime.detail(&older, "t1"), released);
    assert_eq!(runtime.detail(&older, &message.id), whole);
    assert!(matches!(
        runtime.detail(&older, "t2"),
        DetailOutcome::Available { .. }
    ));

    let newer = SessionKey::from_acp("b", "s1", false);
    let _b = reopened(
        &runtime,
        &agent_launch("b"),
        &newer,
        vec![user_chunk("q"), tool_call("t1", &"3".repeat(3_000))],
    )
    .await;
    assert_eq!(runtime.detail(&older, "t2"), released);
    assert_eq!(runtime.detail(&older, &message.id), whole);
    assert!(matches!(
        runtime.detail(&newer, "t1"),
        DetailOutcome::Available { .. }
    ));
    // The agent message still counts in the process bound.
    assert_eq!(
        runtime.inner.detail_bytes.load(Ordering::Relaxed),
        answer.len() + 1 + 3_000
    );
}

#[tokio::test]
async fn media_data_is_read_by_item_and_segment_and_released_under_the_process_bound() {
    let runtime = runtime_with(Retention {
        process_detail: 3_000,
        ..Retention::default()
    });
    let image = |id: &str, data: &str| {
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "Generate",
            "kind": "other",
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "image", "mimeType": "image/png", "data": data } }]
        })
    };
    let older = SessionKey::from_acp("a", "s1", false);
    let first = "A1b2".repeat(500);
    let _a = reopened(
        &runtime,
        &agent_launch("a"),
        &older,
        vec![user_chunk("q"), image("t1", &first)],
    )
    .await;
    assert_eq!(
        runtime.media(&older, "t1", "0"),
        MediaOutcome::Available {
            mime_type: "image/png".into(),
            data: first.clone()
        }
    );
    let snapshot = serde_json::to_string(&runtime.subscribe(&older).unwrap().snapshot).unwrap();
    assert!(
        !snapshot.contains(&first),
        "the snapshot carries no media data"
    );

    let newer = SessionKey::from_acp("b", "s1", false);
    let _b = reopened(
        &runtime,
        &agent_launch("b"),
        &newer,
        vec![user_chunk("q"), image("t1", &"C3d4".repeat(500))],
    )
    .await;
    assert_eq!(
        runtime.media(&older, "t1", "0"),
        MediaOutcome::Unavailable {
            reason: UnavailableReason::Released
        }
    );
    let older_items = runtime.subscribe(&older).unwrap().snapshot.items;
    let t1 = older_items.iter().find(|item| item.id == "t1").unwrap();
    assert!(
        matches!(&t1.kind, ItemKind::ToolCall { media, .. } if media.len() == 1 && media[0].has_data),
        "the segment stays"
    );
    assert!(matches!(
        runtime.media(&newer, "t1", "0"),
        MediaOutcome::Available { .. }
    ));
    assert!(runtime.inner.detail_bytes.load(Ordering::Relaxed) <= 3_000);
    assert!(matches!(
        runtime.media(&SessionKey::from_acp("c", "s1", false), "t1", "0"),
        MediaOutcome::Error { .. }
    ));
}

#[tokio::test]
async fn an_idle_session_is_released_and_opens_again_with_a_new_replay() {
    let runtime = runtime_with(Retention {
        idle_release: Duration::from_millis(40),
        ..Retention::default()
    });
    let key = SessionKey::from_acp("scripted", "s1", false);
    let agent = reopened(&runtime, &launch(), &key, vec![user_chunk("hello")]).await;
    // The managed writer holds the session however long it is idle.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let subscription = runtime.subscribe(&key).unwrap();

    drop(agent);
    let mut subscription = subscription;
    follow(&mut subscription, |snapshot| {
        snapshot.writer == WriterState::None
    })
    .await;
    // A subscriber holds it too.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(runtime.subscribe(&key).is_ok());
    drop(subscription);
    released(&runtime, &key).await;
    assert_eq!(runtime.inner.detail_bytes.load(Ordering::Relaxed), 0);

    let _again = reopened(&runtime, &launch(), &key, vec![user_chunk("hello")]).await;
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.history.source, HistorySource::Replay);
}

fn listing(agent: &str) -> AcpLaunch {
    AcpLaunch {
        agent: agent.into(),
        lists_catalog: true,
        ..launch()
    }
}

fn listed_entry(id: &str, cwd: &str) -> Value {
    json!({ "sessionId": id, "cwd": cwd, "updatedAt": "2026-09-30T10:00:00Z" })
}

fn list_runtime(list: ListBounds) -> AgentRuntime {
    AgentRuntime::new(RuntimeConfig {
        list,
        ..RuntimeConfig::default()
    })
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_folder_list_sends_its_cwd_on_every_page() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("qwen-code"));
    let (list, ()) = tokio::join!(
        runtime.list_folder_sessions(id, Path::new("/work/app")),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "list": {} } }))
                .await;
            let first = agent.expect("session/list").await;
            assert_eq!(first["params"], json!({ "cwd": "/work/app" }));
            agent
                .reply(
                    &first,
                    json!({ "sessions": [listed_entry("s1", "/work/app")], "nextCursor": "p2" }),
                )
                .await;
            let second = agent.expect("session/list").await;
            assert_eq!(
                second["params"],
                json!({ "cursor": "p2", "cwd": "/work/app" })
            );
            agent
                .reply(
                    &second,
                    json!({ "sessions": [listed_entry("s2", "/work/app")] }),
                )
                .await;
        }
    );
    assert_eq!(list.unwrap().sessions.len(), 2);
}

#[cfg(windows)]
#[tokio::test]
async fn qwen_windows_catalog_reads_both_spellings_and_prefers_the_ordinary_key() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let canonical = root.join("Project Пример");
    std::fs::create_dir(&canonical).unwrap();
    let legacy = canonical.to_str().unwrap();
    assert!(legacy.starts_with(r"\\?\"));
    let ordinary = svode_core::system_path::user_facing_path(&canonical);
    let reported_case = ordinary.to_lowercase();
    let outside = root.join("Unrelated");
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("qwen-code"));
    let (list, ()) = tokio::join!(runtime.list_folder_sessions(id, &canonical), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        for (params, result) in [
            (
                json!({ "cwd": ordinary }),
                json!({ "sessions": [listed_entry("shared", &ordinary), listed_entry("old", outside.to_str().unwrap())], "nextCursor": "page2" }),
            ),
            (
                json!({ "cwd": ordinary, "cursor": "page2" }),
                json!({ "sessions": [listed_entry("normal", &reported_case)] }),
            ),
            (
                json!({ "cwd": legacy }),
                json!({ "sessions": [listed_entry("shared", legacy), listed_entry("old", legacy)], "nextCursor": "page2" }),
            ),
            (
                json!({ "cwd": legacy, "cursor": "page2" }),
                json!({ "sessions": [listed_entry("another-old", legacy)] }),
            ),
        ] {
            let request = agent.expect("session/list").await;
            assert_eq!(request["params"], params);
            agent.reply(&request, result).await;
        }
        agent.silent().await;
    });
    let list = list.unwrap();
    let entries = list
        .sessions
        .iter()
        .map(|session| {
            (
                session.key.session_id.as_str(),
                session.cwd.to_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        [
            ("shared", ordinary.as_str()),
            ("normal", ordinary.as_str()),
            ("old", legacy),
            ("another-old", legacy)
        ]
    );
    assert_eq!(list.skipped, 2);
    assert!(!list.truncated);
}

#[cfg(windows)]
#[tokio::test]
async fn qwen_windows_catalog_shares_the_page_limit_across_spellings() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = temp.path().canonicalize().unwrap();
    let ordinary = svode_core::system_path::user_facing_path(&canonical);
    let runtime = list_runtime(ListBounds {
        pages: 2,
        ..ListBounds::default()
    });
    let (id, mut agent) = attached_with(&runtime, &listing("qwen-code"));
    let (list, ()) = tokio::join!(runtime.list_folder_sessions(id, &canonical), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        for (params, result) in [
            (
                json!({ "cwd": ordinary }),
                json!({ "sessions": [listed_entry("normal", &ordinary)], "nextCursor": "2" }),
            ),
            (
                json!({ "cwd": ordinary, "cursor": "2" }),
                json!({ "sessions": [] }),
            ),
        ] {
            let request = agent.expect("session/list").await;
            assert_eq!(request["params"], params);
            agent.reply(&request, result).await;
        }
        agent.silent().await;
    });
    let list = list.unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert!(list.truncated);
}

#[cfg(windows)]
#[tokio::test]
async fn qwen_windows_catalog_surfaces_an_error_from_the_legacy_store() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = temp.path().canonicalize().unwrap();
    let ordinary = svode_core::system_path::user_facing_path(&canonical);
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("qwen-code"));
    let (list, ()) = tokio::join!(runtime.list_folder_sessions(id, &canonical), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        let request = agent.expect("session/list").await;
        assert_eq!(request["params"], json!({ "cwd": ordinary }));
        agent
            .reply(
                &request,
                json!({ "sessions": [listed_entry("normal", &ordinary)] }),
            )
            .await;
        let request = agent.expect("session/list").await;
        assert_eq!(request["params"], json!({ "cwd": canonical }));
        agent.reply(&request, json!({ "sessions": false })).await;
    });
    assert!(matches!(list, Err(AgentRuntimeError::Protocol { .. })));
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Degraded
    );
}

#[tokio::test]
async fn qwen_acp_global_catalog_omits_the_folder_filter() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("qwen-code"));
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        let request = agent.expect("session/list").await;
        assert_eq!(request["params"], json!({}));
        agent.reply(&request, json!({ "sessions": [] })).await;
        agent.silent().await;
    });
    assert_eq!(list.unwrap(), SessionList::default());
}

#[tokio::test]
async fn qwen_acp_replays_and_attaches_with_the_selected_spelling() {
    let temp = tempfile::tempdir().unwrap();
    let checked = temp.path().canonicalize().unwrap();
    let ordinary = PathBuf::from(svode_core::system_path::user_facing_path(&checked));
    let qwen = AdapterRuntimeRegistry;
    for (method, read_only, listed) in [
        ("session/load", true, &checked),
        ("session/load", false, &ordinary),
        ("session/resume", false, &checked),
        ("session/resume", false, &ordinary),
    ] {
        let runtime = AgentRuntime::default();
        let (id, mut agent) = attached_with(
            &runtime,
            &AcpLaunch {
                read_only_open: true,
                ..listing("qwen-code")
            },
        );
        let key = SessionKey::from_acp("qwen-code", "s1", false);
        let cwd = qwen.qwen_session_cwd(&checked, Some(listed));
        let directory = ExistingSessionDirectory::qwen(&checked, &cwd);
        let (opened, ()) = tokio::join!(
            async {
                if read_only {
                    runtime
                        .read_session(id, &key, directory, ExternalLiveness::Free, false)
                        .await
                } else {
                    runtime
                        .open_session(
                            id,
                            &key,
                            directory,
                            ExternalLiveness::Free,
                            UnknownLiveness::Confirmed,
                            &[],
                        )
                        .await
                }
            },
            async {
                agent
                    .initialize(if method == "session/load" {
                        json!({ "loadSession": true })
                    } else {
                        json!({ "sessionCapabilities": { "resume": {} } })
                    })
                    .await;
                let request = agent.expect(method).await;
                assert_eq!(
                    request["params"],
                    json!({ "sessionId": "s1", "cwd": listed, "mcpServers": [] })
                );
                agent.reply(&request, json!({})).await;
                agent.silent().await;
            },
        );
        opened.unwrap();
        assert_eq!(runtime.session(&key).unwrap().cwd, checked);
    }
}

#[tokio::test]
async fn the_session_list_reads_every_page_into_bounded_entries_without_status() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("hermes"));
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        let first = agent.expect("session/list").await;
        assert_eq!(first["params"], json!({}), "no cwd filter, no cursor");
        agent
            .reply(
                &first,
                json!({
                    "sessions": [
                        { "sessionId": "s1", "cwd": "/work/app", "title": "Fix build", "_meta": { "messageCount": 12 } },
                        listed_entry("s2", "/work/app/docs"),
                    ],
                    "nextCursor": "page-2"
                }),
            )
            .await;
        let second = agent.expect("session/list").await;
        assert_eq!(second["params"], json!({ "cursor": "page-2" }));
        agent
            .reply(
                &second,
                json!({
                    "sessions": [
                        listed_entry("s3", "/elsewhere"),
                        listed_entry("s1", "/work/app"),
                        listed_entry("s4", "relative"),
                        { "cwd": "/no-id" },
                    ]
                }),
            )
            .await;
    });
    let list = list.unwrap();
    let ids: Vec<_> = list
        .sessions
        .iter()
        .map(|session| session.key.session_id.as_str())
        .collect();
    assert_eq!(ids, ["s1", "s2", "s3"]);
    assert!(!list.truncated);
    // A repeated id, a relative cwd and an entry without an id.
    assert_eq!(list.skipped, 3);
    let first = &list.sessions[0];
    assert_eq!(first.key.agent, "hermes");
    assert_eq!(first.key.namespace, IdentityNamespace::Acp);
    assert_eq!(first.title.as_deref(), Some("Fix build"));
    assert_eq!(first.updated_at, None);
    assert_eq!(
        list.sessions[1].updated_at.as_deref(),
        Some("2026-09-30T10:00:00Z")
    );
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Ready
    );
}

#[tokio::test]
async fn acp_ids_join_the_native_namespace_only_for_a_launch_with_evidence() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(
        &runtime,
        &AcpLaunch {
            acp_id_is_native: true,
            ..listing("codex")
        },
    );
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        let request = agent.expect("session/list").await;
        agent
            .reply(
                &request,
                json!({ "sessions": [listed_entry("t1", "/work")] }),
            )
            .await;
    });
    let key = &list.unwrap().sessions[0].key;
    assert_eq!(key.namespace, IdentityNamespace::Native);
    assert_eq!(key.agent, "codex");
}

#[tokio::test]
async fn the_list_stops_at_its_bounds_and_marks_the_truncation() {
    let runtime = list_runtime(ListBounds {
        sessions: 2,
        ..ListBounds::default()
    });
    let (id, mut agent) = attached_with(&runtime, &listing("a"));
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        let request = agent.expect("session/list").await;
        agent
            .reply(
                &request,
                json!({
                    "sessions": [listed_entry("s1", "/w"), listed_entry("s2", "/w"), listed_entry("s3", "/w")],
                    "nextCursor": "more"
                }),
            )
            .await;
        agent.silent().await;
    });
    let list = list.unwrap();
    assert_eq!(list.sessions.len(), 2);
    assert!(list.truncated);

    // A cursor the agent repeats would page forever.
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("a"));
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent
            .initialize(json!({ "sessionCapabilities": { "list": {} } }))
            .await;
        for _ in 0..2 {
            let request = agent.expect("session/list").await;
            agent
                .reply(&request, json!({ "sessions": [], "nextCursor": "same" }))
                .await;
        }
        agent.silent().await;
    });
    assert!(list.unwrap().truncated);
}

#[tokio::test]
async fn an_agent_without_session_list_is_not_asked() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("a"));
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent.initialize(json!({ "loadSession": true })).await;
        agent.silent().await;
    });
    assert_eq!(list.unwrap_err(), AgentRuntimeError::ListUnsupported);
}

#[tokio::test]
async fn a_slow_list_times_out_within_its_bound_and_degrades_only_its_connection() {
    let runtime = list_runtime(ListBounds {
        timeout: Duration::from_millis(150),
        ..ListBounds::default()
    });
    let (slow, mut slow_agent) = attached_with(&runtime, &listing("slow"));
    let (other, mut other_agent) = attached_with(&runtime, &listing("other"));
    let started = Instant::now();
    let (slow_list, other_list, (), ()) = tokio::join!(
        runtime.list_sessions(slow),
        runtime.list_sessions(other),
        async {
            slow_agent
                .initialize(json!({ "sessionCapabilities": { "list": {} } }))
                .await;
            slow_agent.expect("session/list").await;
        },
        async {
            other_agent
                .initialize(json!({ "sessionCapabilities": { "list": {} } }))
                .await;
            let request = other_agent.expect("session/list").await;
            other_agent
                .reply(&request, json!({ "sessions": [listed_entry("o1", "/w")] }))
                .await;
        }
    );
    assert_eq!(slow_list.unwrap_err(), AgentRuntimeError::Timeout);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        runtime.connection_status(slow).unwrap().state,
        ConnectionState::Degraded
    );
    assert_eq!(other_list.unwrap().sessions.len(), 1);
    assert_eq!(
        runtime.connection_status(other).unwrap().state,
        ConnectionState::Ready
    );
}

#[tokio::test]
async fn catalog_connections_offer_one_open_listing_connection_per_agent() {
    let runtime = AgentRuntime::default();
    let (first, _first_agent) = attached_with(&runtime, &listing("hermes"));
    let (_second, _second_agent) = attached_with(&runtime, &listing("hermes"));
    let (_scanner, _scanner_agent) = attached_with(&runtime, &launch());
    let (closed, closed_agent) = attached_with(&runtime, &listing("gone"));
    drop(closed_agent);
    runtime.close_connection(closed).await.unwrap();

    assert_eq!(
        runtime.catalog_connections(),
        vec![CatalogConnection {
            connection: first,
            agent: "hermes".into()
        }]
    );
}

#[tokio::test]
async fn a_connection_of_an_agent_with_one_session_per_connection_serves_one_session() {
    let runtime = AgentRuntime::default();
    let launch = AcpLaunch {
        session_per_connection: true,
        draft_session: Default::default(),
        ..listing("pi")
    };
    let (id, mut agent) = attached_with(&runtime, &launch);
    assert_eq!(runtime.catalog_connections().len(), 1);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    // Its list now has only the session's directory.
    assert!(runtime.catalog_connections().is_empty());
    assert_eq!(
        runtime
            .new_session(id, Path::new("/project"), &[])
            .await
            .unwrap_err(),
        AgentRuntimeError::ConnectionTaken
    );
    let other = SessionKey::from_acp("pi", "s2", false);
    assert_eq!(
        runtime
            .open_session(
                id,
                &other,
                Path::new("/project"),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap_err(),
        AgentRuntimeError::ConnectionTaken
    );
    agent.silent().await;
    assert!(runtime.subscribe(&key).is_ok());
}

#[tokio::test]
async fn an_agent_that_declares_no_list_is_no_catalogue_and_its_declaration_is_kept() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &listing("custom-agent"));
    assert_eq!(runtime.declared("custom-agent"), None);
    assert_eq!(
        runtime.catalog_connections().len(),
        1,
        "not initialized yet"
    );
    let (list, ()) = tokio::join!(runtime.list_sessions(id), async {
        agent.initialize(json!({ "loadSession": true })).await;
    });
    assert_eq!(list.unwrap_err(), AgentRuntimeError::ListUnsupported);
    assert!(runtime.catalog_connections().is_empty());

    let declared = runtime.declared("custom-agent").unwrap();
    assert_eq!(declared.name.as_deref(), Some("scripted"));
    assert!(declared.capabilities.load_session);
    assert!(!declared.capabilities.list_sessions);
    // The declaration outlives the connection until the agent changes.
    drop(agent);
    runtime.close_connection(id).await.unwrap();
    assert!(runtime.declared("custom-agent").is_some());
    runtime.restore_declared("custom-agent", None);
    assert_eq!(runtime.declared("custom-agent"), None);
    // What the host kept is what a later process knows before it starts.
    runtime.restore_declared("custom-agent", Some(declared.clone()));
    assert_eq!(runtime.declared("custom-agent"), Some(declared));
}

#[tokio::test]
async fn a_new_session_and_a_finished_turn_announce_a_catalog_change() {
    let runtime = AgentRuntime::default();
    let mut changes = runtime.catalog_changes();
    let (_id, key, mut agent) = session(&runtime).await;
    assert_eq!(changes.recv().await.unwrap().agent, "scripted");

    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("hi")]).unwrap();
    let request = agent.expect("session/prompt").await;
    agent
        .reply(&request, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;
    let change = tokio::time::timeout(Duration::from_secs(2), changes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.agent, "scripted");
}

/// Config option `mode` and the same values as legacy modes, as Codex and
/// Claude Code declare them.
fn mode_settings(current: &str) -> Value {
    json!({
        "sessionId": "s1",
        "configOptions": [
            {
                "id": "mode", "name": "Approval Preset", "category": "mode", "type": "select",
                "currentValue": current,
                "options": [
                    { "value": "read-only", "name": "Read Only" },
                    { "value": "workspace-write", "name": "Default", "description": "User review" },
                    { "value": "agent", "name": "Auto review" }
                ]
            },
            {
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "gpt",
                "options": [{ "group": "OpenAI", "options": [{ "value": "gpt", "name": "GPT" }] }]
            },
            { "id": "fast-mode", "name": "Fast", "type": "boolean", "currentValue": false }
        ],
        "modes": {
            "currentModeId": current,
            "availableModes": [{ "id": "agent", "name": "Auto review" }]
        }
    })
}

fn approval(value: &str) -> SettingValue {
    SettingValue {
        setting: "mode".into(),
        value: value.into(),
    }
}

#[tokio::test]
async fn a_new_session_applies_the_mode_before_it_is_handed_out() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[approval("workspace-write")])
                .await
                .unwrap()
        },
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let set = agent.expect("session/set_config_option").await;
            assert_eq!(
                set["params"],
                json!({ "sessionId": "s1", "configId": "mode", "value": "workspace-write" })
            );
            let mut confirmed = mode_settings("workspace-write");
            confirmed.as_object_mut().unwrap().remove("sessionId");
            confirmed.as_object_mut().unwrap().remove("modes");
            agent.reply(&set, confirmed).await;
        }
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    let ids: Vec<_> = snapshot.settings.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["mode", "model"], "boolean options are not modelled");
    let mode = &snapshot.settings[0];
    assert_eq!(mode.category, crate::activity::SettingCategory::Mode);
    assert_eq!(mode.current_value, "workspace-write");
    assert_eq!(mode.options[1].description.as_deref(), Some("User review"));
    assert_eq!(snapshot.settings[1].options[0].value, "gpt");
    agent.silent().await;
}

#[tokio::test]
async fn an_undeclared_mode_closes_the_new_session_without_a_prompt() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let settings = [approval("agent-full-access")];
    let (created, ()) = tokio::join!(
        runtime.new_session(id, Path::new("/project"), &settings),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let close = agent.expect("session/close").await;
            assert_eq!(close["params"], json!({ "sessionId": "s1" }));
            agent.reply(&close, json!({})).await;
        }
    );
    assert_eq!(
        created,
        Err(AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "agent-full-access".into(),
            reason: SettingRefusal::NotDeclared,
        })
    );
    let key = SessionKey::from_acp("scripted", "s1", false);
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(runtime.writers().writer(&key), None);
    agent.silent().await;
}

#[tokio::test]
async fn a_mode_the_agent_refuses_closes_the_new_session() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let settings = [approval("workspace-write")];
    let (created, ()) = tokio::join!(
        runtime.new_session(id, Path::new("/project"), &settings),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let set = agent.expect("session/set_config_option").await;
            agent
                .send(json!({
                    "jsonrpc": "2.0", "id": set["id"],
                    "error": { "code": -32602, "message": "not allowed" }
                }))
                .await;
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    assert_eq!(
        created,
        Err(AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "workspace-write".into(),
            reason: SettingRefusal::Agent {
                message: "not allowed".into()
            },
        })
    );
    agent.silent().await;
}

#[tokio::test]
async fn an_unconfirmed_mode_is_refused() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let settings = [approval("workspace-write")];
    let (created, ()) = tokio::join!(
        runtime.new_session(id, Path::new("/project"), &settings),
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let set = agent.expect("session/set_config_option").await;
            agent.reply(&set, mode_settings("agent")).await;
        }
    );
    assert!(matches!(
        created,
        Err(AgentRuntimeError::SettingRefused {
            reason: SettingRefusal::Agent { .. },
            ..
        })
    ));
    // Without a declared `close` the agent keeps the session idle; the
    // runtime does not hand it out.
    let key = SessionKey::from_acp("scripted", "s1", false);
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(runtime.writers().writer(&key), None);
    agent.silent().await;
}

fn device(values: &[SettingValue]) -> LaunchValues {
    LaunchValues {
        portable: Vec::new(),
        device: values.to_vec(),
    }
}

#[tokio::test]
async fn a_launch_session_moves_the_launch_claim_to_its_canonical_key() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let writers = runtime.writers();
    let claim = writers.claim_launch("launch-one", Writer::Acp).unwrap();
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_launch_session(
                    id,
                    Path::new("/project"),
                    &device(&[approval("workspace-write")]),
                    claim,
                )
                .await
                .unwrap()
        },
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let set = agent.expect("session/set_config_option").await;
            let mut confirmed = mode_settings("workspace-write");
            confirmed.as_object_mut().unwrap().remove("sessionId");
            confirmed.as_object_mut().unwrap().remove("modes");
            agent.reply(&set, confirmed).await;
        }
    );
    assert_eq!(writers.writer(&key), Some(Writer::Acp));
    // The launch id no longer holds a slot: the claim moved, not doubled.
    drop(writers.claim_launch("launch-one", Writer::Pty).unwrap());
    assert_eq!(
        writers
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed
            )
            .err(),
        Some(WriterRefusal::WriterActive {
            writer: Writer::Acp
        })
    );
    assert_eq!(
        runtime.watch(&key).unwrap().snapshot.writer,
        crate::activity::WriterState::Acp
    );
    agent.silent().await;
}

#[tokio::test]
async fn a_refused_launch_value_frees_the_launch_and_leaves_the_session_of_an_agent_without_deletion()
 {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let writers = runtime.writers();
    let claim = writers.claim_launch("launch-one", Writer::Acp).unwrap();
    let values = device(&[approval("agent-full-access")]);
    let (created, ()) = tokio::join!(
        runtime.new_launch_session(id, Path::new("/project"), &values, claim),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {}, "delete": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    let refused = created.unwrap_err();
    assert!(matches!(
        refused.error,
        AgentRuntimeError::SettingRefused {
            reason: SettingRefusal::NotDeclared,
            ..
        }
    ));
    let key = SessionKey::from_acp("scripted", "s1", false);
    // Without evidence of a trace-free draft the session stays in the
    // agent's list; Svode deletes it by no other means.
    assert_eq!(refused.left, Some(key.clone()));
    assert_eq!(writers.writer(&key), None);
    assert!(runtime.subscribe(&key).is_err());
    assert!(writers.claim_launch("launch-one", Writer::Pty).is_ok());
    agent.silent().await;
}

/// Codex-like declarations: mode first, reasoning, then the model, whose
/// change declares the reasoning anew.
fn launch_declaration(model: &str, efforts: &[&str]) -> Value {
    let efforts: Vec<Value> = efforts
        .iter()
        .map(|effort| json!({ "value": effort, "name": effort }))
        .collect();
    json!({
        "sessionId": "s1",
        "configOptions": [
            {
                "id": "mode", "name": "Approval Preset", "category": "mode", "type": "select",
                "currentValue": "agent",
                "options": [
                    { "value": "workspace-write", "name": "Default" },
                    { "value": "agent", "name": "Auto review" }
                ]
            },
            {
                "id": "reasoning_effort", "name": "Reasoning", "category": "thought_level",
                "type": "select", "currentValue": "low", "options": efforts
            },
            {
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": model,
                "options": [{ "value": "gpt-a", "name": "A" }, { "value": "gpt-b", "name": "B" }]
            }
        ]
    })
}

fn confirm(mut declaration: Value, setting: &str, value: &str) -> Value {
    let object = declaration.as_object_mut().unwrap();
    object.remove("sessionId");
    for option in object["configOptions"].as_array_mut().unwrap() {
        if option["id"] == setting {
            option["currentValue"] = json!(value);
        }
    }
    declaration
}

#[tokio::test]
async fn launch_values_apply_the_model_first_then_in_the_order_declared_after_it() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let claim = runtime
        .writers()
        .claim_launch("launch-one", Writer::Acp)
        .unwrap();
    let values = LaunchValues {
        portable: vec![
            SettingValue {
                setting: "reasoning_effort".into(),
                value: "ultra".into(),
            },
            SettingValue {
                setting: "model".into(),
                value: "gpt-b".into(),
            },
        ],
        device: vec![approval("workspace-write")],
    };
    let (created, ()) = tokio::join!(
        runtime.new_launch_session(id, Path::new("/project"), &values, claim),
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            // `ultra` is declared only after the model changes.
            agent
                .reply(&new_session, launch_declaration("gpt-a", &["low", "high"]))
                .await;
            let model = agent.expect("session/set_config_option").await;
            assert_eq!(model["params"]["configId"], "model");
            assert_eq!(model["params"]["value"], "gpt-b");
            let declared = launch_declaration("gpt-b", &["low", "ultra"]);
            agent
                .reply(&model, confirm(declared.clone(), "model", "gpt-b"))
                .await;
            let mode = agent.expect("session/set_config_option").await;
            assert_eq!(mode["params"]["configId"], "mode");
            let declared = confirm(declared, "model", "gpt-b");
            agent
                .reply(&mode, confirm(declared.clone(), "mode", "workspace-write"))
                .await;
            let effort = agent.expect("session/set_config_option").await;
            assert_eq!(effort["params"]["configId"], "reasoning_effort");
            assert_eq!(effort["params"]["value"], "ultra");
            let declared = confirm(declared, "mode", "workspace-write");
            agent
                .reply(&effort, confirm(declared, "reasoning_effort", "ultra"))
                .await;
        }
    );
    let key = created.unwrap();
    let settings = runtime.subscribe(&key).unwrap().snapshot.settings;
    let current: Vec<_> = settings
        .iter()
        .map(|setting| (setting.id.as_str(), setting.current_value.as_str()))
        .collect();
    assert_eq!(
        current,
        [
            ("mode", "workspace-write"),
            ("reasoning_effort", "ultra"),
            ("model", "gpt-b")
        ]
    );
    agent.silent().await;
}

#[tokio::test]
async fn a_portable_value_of_a_setting_declared_as_the_mode_refuses_the_launch() {
    let runtime = AgentRuntime::default();
    let launch = AcpLaunch {
        draft_session: DraftSession::Traceless,
        ..launch()
    };
    let (id, mut agent) = attached_with(&runtime, &launch);
    let claim = runtime
        .writers()
        .claim_launch("launch-one", Writer::Acp)
        .unwrap();
    // A catalog edited by hand carries the mode; the device chose none.
    let values = LaunchValues {
        portable: vec![approval("workspace-write")],
        device: Vec::new(),
    };
    let (created, ()) = tokio::join!(
        runtime.new_launch_session(id, Path::new("/project"), &values, claim),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent
                .reply(&new_session, launch_declaration("gpt-a", &["low"]))
                .await;
            // No value is sent: the session closes without a prompt.
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    let refused = created.unwrap_err();
    assert_eq!(
        refused.error,
        AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "workspace-write".into(),
            reason: SettingRefusal::ModeFromCatalog,
        }
    );
    assert_eq!(refused.left, None);
    agent.silent().await;
}

#[tokio::test]
async fn a_refused_launch_of_an_agent_with_draft_deletion_deletes_its_session() {
    let runtime = AgentRuntime::default();
    let launch = AcpLaunch {
        draft_session: DraftSession::Deleted,
        ..launch()
    };
    let (id, mut agent) = attached_with(&runtime, &launch);
    let claim = runtime
        .writers()
        .claim_launch("launch-one", Writer::Acp)
        .unwrap();
    let values = LaunchValues {
        portable: vec![SettingValue {
            setting: "model".into(),
            value: "gpt-stale".into(),
        }],
        device: Vec::new(),
    };
    let (created, ()) = tokio::join!(
        runtime.new_launch_session(id, Path::new("/project"), &values, claim),
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {}, "delete": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent
                .reply(&new_session, launch_declaration("gpt-a", &["low"]))
                .await;
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
            let delete = agent.expect("session/delete").await;
            assert_eq!(delete["params"]["sessionId"], "s1");
            agent.reply(&delete, json!({})).await;
        }
    );
    let refused = created.unwrap_err();
    assert!(matches!(
        refused.error,
        AgentRuntimeError::SettingRefused {
            reason: SettingRefusal::NotDeclared,
            ..
        }
    ));
    assert_eq!(refused.left, None);
    agent.silent().await;
}

#[tokio::test]
async fn legacy_modes_are_one_mode_setting_changed_by_set_mode() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[approval("plan")])
                .await
                .unwrap()
        },
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            agent
                .reply(
                    &new_session,
                    json!({
                        "sessionId": "s1",
                        "modes": {
                            "currentModeId": "default",
                            "availableModes": [
                                { "id": "default", "name": "Manual" },
                                { "id": "plan", "name": "Plan", "description": "Plan first" }
                            ]
                        }
                    }),
                )
                .await;
            let set = agent.expect("session/set_mode").await;
            assert_eq!(
                set["params"],
                json!({ "sessionId": "s1", "modeId": "plan" })
            );
            agent.reply(&set, json!({})).await;
        }
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    let mode = &subscription.snapshot.settings[0];
    assert_eq!(
        (mode.id.as_str(), mode.current_value.as_str()),
        ("mode", "plan")
    );
    assert_eq!(mode.options.len(), 2);

    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "default" }),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot.settings[0].current_value == "default"
    })
    .await;
}

#[tokio::test]
async fn a_config_option_update_replaces_the_session_settings() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
        }
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    assert_eq!(subscription.snapshot.settings[0].current_value, "agent");
    let mut update = mode_settings("read-only");
    let options = update["configOptions"].take();
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "config_option_update", "configOptions": options }),
        )
        .await;
    let deltas = follow(&mut subscription, |snapshot| {
        snapshot.settings[0].current_value == "read-only"
    })
    .await;
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta.change, Change::Settings(_)))
    );
}

#[tokio::test]
async fn a_setting_changes_once_the_agent_confirms_it_and_a_refusal_keeps_the_value() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        async {
            agent
                .initialize(json!({ "sessionCapabilities": { "close": {} } }))
                .await;
            let new_session = agent.expect("session/new").await;
            agent.reply(&new_session, mode_settings("agent")).await;
        }
    );
    let confirmed = |current: &str| {
        let mut settings = mode_settings(current);
        settings.as_object_mut().unwrap().remove("sessionId");
        settings.as_object_mut().unwrap().remove("modes");
        settings
    };

    let read_only = approval("read-only");
    let (changed, ()) = tokio::join!(runtime.set_setting(&key, &read_only), async {
        let set = agent.expect("session/set_config_option").await;
        assert_eq!(
            set["params"],
            json!({ "sessionId": "s1", "configId": "mode", "value": "read-only" })
        );
        agent.reply(&set, confirmed("read-only")).await;
    });
    assert_eq!(changed, Ok(()));
    let current = |runtime: &AgentRuntime| {
        runtime.subscribe(&key).unwrap().snapshot.settings[0]
            .current_value
            .clone()
    };
    assert_eq!(current(&runtime), "read-only");

    // A value the session does not declare never reaches the agent.
    assert_eq!(
        runtime
            .set_setting(&key, &approval("agent-full-access"))
            .await,
        Err(AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "agent-full-access".into(),
            reason: SettingRefusal::NotDeclared,
        })
    );
    agent.silent().await;

    let workspace_write = approval("workspace-write");
    let (refused, ()) = tokio::join!(runtime.set_setting(&key, &workspace_write), async {
        let set = agent.expect("session/set_config_option").await;
        agent
            .send(json!({
                "jsonrpc": "2.0", "id": set["id"],
                "error": { "code": -32602, "message": "not allowed" }
            }))
            .await;
    });
    assert!(matches!(
        refused,
        Err(AgentRuntimeError::SettingRefused {
            reason: SettingRefusal::Agent { .. },
            ..
        })
    ));
    assert_eq!(current(&runtime), "read-only", "a refusal keeps the value");

    // A session the runtime no longer drives does not change.
    let ((), ()) = tokio::join!(
        async { runtime.release_session(&key).await.unwrap() },
        async {
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    assert_eq!(
        runtime.set_setting(&key, &approval("agent")).await,
        Err(AgentRuntimeError::WriterRequired)
    );
    agent.silent().await;
}

#[tokio::test]
async fn commands_and_usage_reach_the_snapshot_as_session_controls() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached(&runtime);
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        async {
            agent.initialize(json!({})).await;
            let new_session = agent.expect("session/new").await;
            agent
                .reply(&new_session, json!({ "sessionId": "s1" }))
                .await;
        }
    );
    let mut subscription = runtime.subscribe(&key).unwrap();
    assert!(subscription.snapshot.commands.is_empty());
    assert_eq!(subscription.snapshot.usage, None);
    agent
        .update(
            "s1",
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "review", "description": "Review changes", "input": { "hint": "focus" } },
                    { "name": "init", "description": "Create AGENTS.md", "input": null },
                    { "name": "two words", "description": "not a command name" },
                    { "description": "no name" }
                ]
            }),
        )
        .await;
    agent
        .update(
            "s1",
            json!({
                "sessionUpdate": "usage_update", "used": 53000, "size": 200000,
                "cost": { "amount": 0.045, "currency": "USD" }
            }),
        )
        .await;
    let deltas = follow(&mut subscription, |snapshot| snapshot.usage.is_some()).await;
    let snapshot = &subscription.snapshot;
    let commands: Vec<_> = snapshot
        .commands
        .iter()
        .map(|command| (command.name.as_str(), command.hint.as_deref()))
        .collect();
    assert_eq!(commands, [("review", Some("focus")), ("init", None)]);
    let usage = snapshot.usage.as_ref().unwrap();
    assert_eq!((usage.used, usage.size), (53000, 200000));
    let cost = usage.cost.as_ref().unwrap();
    assert_eq!((cost.amount, cost.currency.as_str()), (0.045, "USD"));
    assert!(snapshot.items.is_empty(), "usage is not a timeline item");
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta.change, Change::Commands(_)))
    );

    // Usage without a cost replaces the last report.
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "usage_update", "used": 60000, "size": 200000 }),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot
            .usage
            .as_ref()
            .is_some_and(|usage| usage.used == 60000)
    })
    .await;
    assert_eq!(subscription.snapshot.usage.as_ref().unwrap().cost, None);
}

#[tokio::test]
async fn an_opened_session_reports_its_settings_and_keeps_replayed_ones() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let mut options = mode_settings("read-only");
    let options = options["configOptions"].take();
    reopened(
        &runtime,
        &launch(),
        &key,
        vec![json!({ "sessionUpdate": "config_option_update", "configOptions": options })],
    )
    .await;
    // The load answer declares nothing: the replayed settings stay.
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.settings[0].current_value, "read-only");

    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            let mut declared = mode_settings("agent");
            declared.as_object_mut().unwrap().remove("sessionId");
            agent.reply(&load, declared).await;
        }
    );
    opened.unwrap();
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.settings[0].current_value, "agent");
}

/// The load answer of session `s1` with the mode `current`.
fn loaded(current: &str) -> Value {
    let mut declared = mode_settings(current);
    declared.as_object_mut().unwrap().remove("sessionId");
    declared
}

#[tokio::test]
async fn an_attached_session_applies_the_plan_before_it_is_handed_out() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let (id, mut agent) = attached(&runtime);
    let plan = [approval("workspace-write")];
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &plan,
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.reply(&load, loaded("agent")).await;
            let set = agent.expect("session/set_config_option").await;
            assert_eq!(
                set["params"],
                json!({ "sessionId": "s1", "configId": "mode", "value": "workspace-write" })
            );
            let mut confirmed = loaded("workspace-write");
            confirmed.as_object_mut().unwrap().remove("modes");
            agent.reply(&set, confirmed).await;
        }
    );
    opened.unwrap();
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::Acp);
    assert_eq!(snapshot.settings[0].current_value, "workspace-write");
    agent.silent().await;

    // The prompt comes only after the plan.
    runtime.prompt(&key, &[PromptPart::text("go on")]).unwrap();
    agent.expect("session/prompt").await;
}

#[tokio::test]
async fn a_plan_value_the_session_does_not_declare_closes_it_without_a_prompt() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let (id, mut agent) = attached(&runtime);
    let plan = [approval("agent-full-access")];
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &plan,
        ),
        async {
            agent
                .initialize(json!({
                    "loadSession": true,
                    "sessionCapabilities": { "close": {} }
                }))
                .await;
            let load = agent.expect("session/load").await;
            agent.reply(&load, loaded("agent")).await;
            let close = agent.expect("session/close").await;
            assert_eq!(close["params"], json!({ "sessionId": "s1" }));
            agent.reply(&close, json!({})).await;
        }
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "agent-full-access".into(),
            reason: SettingRefusal::NotDeclared,
        })
    );
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(runtime.writers().writer(&key), None);
    agent.silent().await;
}

#[tokio::test]
async fn a_plan_value_the_agent_refuses_leaves_the_read_history_and_frees_the_writer() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let ((), ()) = tokio::join!(
        async {
            runtime
                .read_session(
                    id,
                    &key,
                    Path::new("/project"),
                    ExternalLiveness::Free,
                    false,
                )
                .await
                .unwrap()
        },
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.reply(&load, loaded("read-only")).await;
        }
    );
    let plan = [approval("workspace-write")];
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &plan,
        ),
        async {
            let load = agent.expect("session/load").await;
            agent.reply(&load, loaded("read-only")).await;
            let set = agent.expect("session/set_config_option").await;
            agent
                .send(json!({
                    "jsonrpc": "2.0", "id": set["id"],
                    "error": { "code": -32602, "message": "not allowed" }
                }))
                .await;
        }
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::SettingRefused {
            setting: "mode".into(),
            value: "workspace-write".into(),
            reason: SettingRefusal::Agent {
                message: "not allowed".into()
            },
        })
    );
    // The chat keeps showing what it read; nothing drives the session.
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::None);
    assert_eq!(snapshot.settings[0].current_value, "read-only");
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("go on")]),
        Err(AgentRuntimeError::WriterRequired)
    );
    agent.silent().await;
}

#[tokio::test]
async fn a_session_the_connection_drives_takes_the_plan_of_another_opening() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let (id, mut agent) = attached(&runtime);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.reply(&load, loaded("agent")).await;
        }
    );
    opened.unwrap();
    let plan = [approval("read-only")];
    let (again, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &plan,
        ),
        async {
            let set = agent.expect("session/set_config_option").await;
            let mut confirmed = loaded("read-only");
            confirmed.as_object_mut().unwrap().remove("modes");
            agent.reply(&set, confirmed).await;
        }
    );
    again.unwrap();
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.settings[0].current_value, "read-only");
    agent.silent().await;
}

fn reading(writer_refusal: Option<&str>) -> AcpLaunch {
    AcpLaunch {
        read_only_open: true,
        reads_during_external_turn: true,
        writer_refusal: writer_refusal.map(str::to_string),
        session_per_connection: false,
        draft_session: Default::default(),
        ..launch()
    }
}

/// Reads `key` on connection `id`; the agent answers `session/load` after
/// replaying `replay` and then `session/close` where it declares `close`.
async fn read(
    runtime: &AgentRuntime,
    id: ConnectionId,
    agent: &mut ScriptedAgent,
    key: &SessionKey,
    replay: Vec<Value>,
    close: bool,
) -> Result<(), AgentRuntimeError> {
    read_with(
        runtime,
        id,
        agent,
        key,
        replay,
        close,
        (ExternalLiveness::Unknown, false),
    )
    .await
}

/// [`read`] with the host's liveness and open turn of the session.
async fn read_with(
    runtime: &AgentRuntime,
    id: ConnectionId,
    agent: &mut ScriptedAgent,
    key: &SessionKey,
    replay: Vec<Value>,
    close: bool,
    (liveness, turn_open): (ExternalLiveness, bool),
) -> Result<(), AgentRuntimeError> {
    let (read, ()) = tokio::join!(
        runtime.read_session(id, key, Path::new("/project"), liveness, turn_open),
        async {
            let load = agent.expect("session/load").await;
            assert_eq!(load["params"]["sessionId"], key.session_id.as_str());
            for update in replay {
                agent.update(&key.session_id, update).await;
            }
            agent.reply(&load, json!({})).await;
            if close {
                let close = agent.expect("session/close").await;
                assert_eq!(close["params"]["sessionId"], key.session_id.as_str());
                agent.reply(&close, json!({})).await;
            }
        }
    );
    read
}

fn messages(snapshot: &SessionSnapshot) -> Vec<String> {
    snapshot
        .items
        .iter()
        .map(|item| item.summary.clone())
        .collect()
}

#[tokio::test]
async fn reading_replays_the_history_then_closes_the_session_without_a_writer() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let (initialized, ()) = tokio::join!(
        runtime.read_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false
        ),
        async {
            agent
                .initialize(json!({ "loadSession": true, "sessionCapabilities": { "close": {} } }))
                .await;
            let load = agent.expect("session/load").await;
            agent.update("s7", user_chunk("Read the plan")).await;
            agent.update("s7", agent_chunk("Done")).await;
            agent.reply(&load, json!({})).await;
            let close = agent.expect("session/close").await;
            agent.reply(&close, json!({})).await;
        }
    );
    initialized.unwrap();

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(messages(&snapshot), vec!["Read the plan", "Done"]);
    assert_eq!(
        snapshot.history,
        HistoryState {
            source: HistorySource::Replay,
            available: true,
            truncated_items: None,
            truncated_turns: None
        }
    );
    assert_eq!(snapshot.writer, WriterState::None);
    assert_eq!(runtime.writers().writer(&key), None);

    // The snapshot does not follow the session, and no prompt reaches it.
    agent.update("s7", agent_chunk("Later")).await;
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("Next")]),
        Err(AgentRuntimeError::WriterRequired)
    );
    agent.silent().await;
    assert_eq!(runtime.subscribe(&key).unwrap().snapshot, snapshot);

    // Reading again replays the session anew.
    read(
        &runtime,
        id,
        &mut agent,
        &key,
        vec![
            user_chunk("Read the plan"),
            agent_chunk("Done"),
            user_chunk("Thanks"),
        ],
        true,
    )
    .await
    .unwrap();
    let again = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(messages(&again), vec!["Read the plan", "Done", "Thanks"]);
    assert_eq!(again.writer, WriterState::None);
    agent.silent().await;
}

#[tokio::test]
async fn an_agent_without_close_keeps_the_read_session_attached_and_idle() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let (initialized, ()) = tokio::join!(
        runtime.read_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.update("s7", user_chunk("Hello")).await;
            agent.reply(&load, json!({})).await;
        }
    );
    initialized.unwrap();
    agent.silent().await;
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(messages(&snapshot), vec!["Hello"]);
    assert_eq!(runtime.writers().writer(&key), None);
}

/// Reads `key` as the first call of a connection whose agent declares
/// `session/load` without `close`.
async fn first_read_without_close(
    runtime: &AgentRuntime,
    id: ConnectionId,
    agent: &mut ScriptedAgent,
    key: &SessionKey,
) {
    let (read, ()) = tokio::join!(
        runtime.read_session(
            id,
            key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.update(&key.session_id, user_chunk("Hello")).await;
            agent.reply(&load, json!({})).await;
        }
    );
    read.unwrap();
}

#[tokio::test]
async fn a_process_that_keeps_its_loaded_sessions_never_loads_one_again() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let keeping = AcpLaunch {
        keeps_loaded_sessions: true,
        ..reading(None)
    };
    let (id, mut agent) = attached_with(&runtime, &keeping);
    first_read_without_close(&runtime, id, &mut agent, &key).await;

    // DF-177 R3: the process still holds the session it read, so neither
    // a refresh nor attaching it loads that copy there again.
    assert_eq!(
        runtime
            .read_session(
                id,
                &key,
                Path::new("/project"),
                ExternalLiveness::Unknown,
                false
            )
            .await
            .unwrap_err(),
        AgentRuntimeError::ConnectionTaken
    );
    assert_eq!(
        runtime
            .open_session(
                id,
                &key,
                Path::new("/project"),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap_err(),
        AgentRuntimeError::ConnectionTaken
    );
    agent.silent().await;
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        messages(&runtime.subscribe(&key).unwrap().snapshot),
        vec!["Hello"]
    );

    // Another process reads it, attaches it and its turns go on there.
    let (other, mut agent) = attached_with(&runtime, &keeping);
    first_read_without_close(&runtime, other, &mut agent, &key).await;
    let (attached, mut agent) = attached_with(&runtime, &keeping);
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            attached,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            agent.initialize(json!({ "loadSession": true })).await;
            let load = agent.expect("session/load").await;
            agent.reply(&load, json!({})).await;
        }
    );
    opened.unwrap();
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    // A session the runtime drives is followed without a load.
    runtime
        .read_session(
            other,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false,
        )
        .await
        .unwrap();
    agent.silent().await;

    // Without the evidence one process reads the session again.
    let shared = SessionKey::from_acp("scripted", "s8", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    first_read_without_close(&runtime, id, &mut agent, &shared).await;
    read(&runtime, id, &mut agent, &shared, vec![], false)
        .await
        .unwrap();
    agent.silent().await;
}

#[tokio::test]
async fn reading_goes_on_while_another_process_writes_unless_the_agent_refuses() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let _pty = runtime
        .writers()
        .claim(
            &key,
            Writer::Pty,
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
        )
        .unwrap();
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    agent_initialized(&runtime, id, &mut agent).await;
    read(
        &runtime,
        id,
        &mut agent,
        &key,
        vec![user_chunk("Hello")],
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        messages(&runtime.subscribe(&key).unwrap().snapshot),
        vec!["Hello"]
    );
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Pty));

    // An agent that refuses a session another of its clients writes to.
    let other = SessionKey::from_acp("scripted", "s8", false);
    let (id, mut agent) = attached_with(&runtime, &reading(Some("thread_active_writer")));
    agent_initialized(&runtime, id, &mut agent).await;
    let (refused, ()) = tokio::join!(
        runtime.read_session(
            id,
            &other,
            Path::new("/project"),
            ExternalLiveness::ExternalActive,
            false,
        ),
        async {
            let load = agent.expect("session/load").await;
            agent
            .send(json!({
                "jsonrpc": "2.0",
                "id": load["id"],
                "error": {
                    "code": -32600,
                    "message": "Invalid request: This Codex session is in use by another Codex client",
                    "data": { "reason": "thread_active_writer", "threadId": "s8" }
                }
            }))
            .await;
        }
    );
    assert_eq!(
        refused,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::ExternalActive
        })
    );
    assert!(runtime.subscribe(&other).is_err());
    agent.silent().await;
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Ready
    );

    // Opening with a writer gets the same refusal and frees the slot.
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &other,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            let load = agent.expect("session/load").await;
            agent
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": load["id"],
                    "error": { "code": -32600, "message": "in use", "data": { "reason": "thread_active_writer" } }
                }))
                .await;
        }
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::ExternalActive
        })
    );
    assert_eq!(runtime.writers().writer(&other), None);
}

#[tokio::test]
async fn while_another_process_may_run_a_turn_only_an_agent_with_evidence_reads_the_session() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached_with(
        &runtime,
        &AcpLaunch {
            reads_during_external_turn: false,
            ..reading(None)
        },
    );
    agent_initialized(&runtime, id, &mut agent).await;
    // An external writer, or a turn open with nothing known of who runs
    // it: the agent hears nothing of the session.
    for (liveness, turn_open) in [
        (ExternalLiveness::ExternalActive, false),
        (ExternalLiveness::ExternalActive, true),
        (ExternalLiveness::Unknown, true),
    ] {
        assert_eq!(
            runtime
                .read_session(id, &key, Path::new("/project"), liveness, turn_open)
                .await,
            Err(AgentRuntimeError::ReadOnlyUnsupported),
            "{liveness:?} {turn_open}"
        );
    }
    agent.silent().await;
    assert!(runtime.subscribe(&key).is_err());
    // Without a turn another process may run, it is read as before.
    for evidence in [
        (ExternalLiveness::Unknown, false),
        (ExternalLiveness::Free, true),
    ] {
        read_with(
            &runtime,
            id,
            &mut agent,
            &key,
            vec![user_chunk("Hello")],
            true,
            evidence,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        messages(&runtime.subscribe(&key).unwrap().snapshot),
        vec!["Hello"]
    );

    // An agent with the evidence reads it during such a turn too.
    let other = SessionKey::from_acp("scripted", "s8", false);
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    agent_initialized(&runtime, id, &mut agent).await;
    for evidence in [
        (ExternalLiveness::ExternalActive, false),
        (ExternalLiveness::Unknown, true),
    ] {
        read_with(
            &runtime,
            id,
            &mut agent,
            &other,
            vec![user_chunk("Hello")],
            true,
            evidence,
        )
        .await
        .unwrap();
    }
    assert_eq!(runtime.writers().writer(&other), None);
    agent.silent().await;
}

/// Initializes the connection through a read of a session the agent does
/// not have; nothing is registered.
async fn agent_initialized(runtime: &AgentRuntime, id: ConnectionId, agent: &mut ScriptedAgent) {
    let missing = SessionKey::from_acp("scripted", "missing", false);
    let (read, ()) = tokio::join!(
        runtime.read_session(
            id,
            &missing,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false
        ),
        async {
            agent
                .initialize(json!({ "loadSession": true, "sessionCapabilities": { "close": {} } }))
                .await;
            let load = agent.expect("session/load").await;
            agent
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": load["id"],
                    "error": { "code": -32002, "message": "Resource not found" }
                }))
                .await;
        }
    );
    assert!(matches!(read, Err(AgentRuntimeError::Agent { .. })));
    assert!(runtime.subscribe(&missing).is_err());
}

#[tokio::test]
async fn without_read_only_evidence_the_history_is_not_read_and_an_external_writer_refuses_opening()
{
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let (id, mut agent) = attached(&runtime);
    assert_eq!(
        runtime
            .read_session(
                id,
                &key,
                Path::new("/project"),
                ExternalLiveness::Unknown,
                false
            )
            .await,
        Err(AgentRuntimeError::ReadOnlyUnsupported)
    );
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::ExternalActive,
            UnknownLiveness::Confirmed,
            &[],
        ),
        agent.initialize(json!({ "loadSession": true }))
    );
    assert_eq!(
        opened,
        Err(AgentRuntimeError::WriterRefused {
            refusal: WriterRefusal::ExternalActive
        })
    );
    agent.silent().await;
    assert!(runtime.subscribe(&key).is_err());

    // An agent that does not replay history is not read either.
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let (read, ()) = tokio::join!(
        runtime.read_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false
        ),
        agent.initialize(json!({ "sessionCapabilities": { "resume": {} } }))
    );
    assert_eq!(read, Err(AgentRuntimeError::ReadOnlyUnsupported));
    agent.silent().await;
}

#[tokio::test]
async fn a_session_the_runtime_drives_is_not_read_again() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &reading(None));
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    runtime
        .read_session(
            id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Unknown,
            false,
        )
        .await
        .unwrap();
    agent.silent().await;
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.writer,
        WriterState::Acp
    );
}

/// A `/bin/sh` ACP agent that answers `initialize` with the agent version
/// `<$SVODE_PROBE or ->|<home when $HOME is set>` and an empty
/// `session/list`, so a test sees the environment of the process.
#[cfg(unix)]
fn sh_agent(env: &[(&str, &str)]) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}}},"agentInfo":{"name":"sh","version":"%s|%s"}}}\n' "$id" "${SVODE_PROBE:--}" "${HOME:+home}";;
    *'"method":"session/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessions":[]}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s1"}}\n' "$id";;
  esac
done"#;
    AcpLaunch {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), SCRIPT.into()],
        env: env
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        cwd: std::env::temp_dir(),
        ..launch()
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_launch_plan_with_one_session_per_connection_starts_another_after_a_session() {
    let runtime = AgentRuntime::default();
    let plan = AcpLaunch {
        agent: "pi".into(),
        lists_catalog: true,
        session_per_connection: true,
        draft_session: Default::default(),
        ..sh_agent(&[])
    };
    let catalog = runtime.acquire(plan.clone()).await.unwrap();
    runtime
        .new_session(catalog.connection(), Path::new("/project"), &[])
        .await
        .unwrap();
    let next = runtime.acquire(plan.clone()).await.unwrap();
    assert_ne!(next.connection(), catalog.connection());
    assert_eq!(
        runtime.catalog_connections(),
        vec![CatalogConnection {
            connection: next.connection(),
            agent: "pi".into()
        }]
    );
    // An agent without the rule keeps sharing its connection.
    let shared = runtime.acquire(sh_agent(&[])).await.unwrap();
    runtime
        .new_session(shared.connection(), Path::new("/project"), &[])
        .await
        .unwrap();
    let again = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert_eq!(again.connection(), shared.connection());
    runtime.shutdown().await;
}

#[cfg(unix)]
fn version(runtime: &AgentRuntime, lease: &ConnectionLease) -> String {
    runtime
        .connection_status(lease.connection())
        .unwrap()
        .agent
        .unwrap()
        .version
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn one_launch_plan_shares_its_connection_and_another_provenance_gets_its_own() {
    let runtime = AgentRuntime::default();
    let shared = runtime.acquire(sh_agent(&[])).await.unwrap();
    let again = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert_eq!(shared.connection(), again.connection());

    // A Routine caller token is part of its launch plan.
    let first = runtime
        .acquire(sh_agent(&[("SVODE_PROBE", "token-a")]))
        .await
        .unwrap();
    let second = runtime
        .acquire(sh_agent(&[("SVODE_PROBE", "token-b")]))
        .await
        .unwrap();
    let connections = [shared.connection(), first.connection(), second.connection()];
    assert_eq!(
        connections.iter().collect::<HashSet<_>>().len(),
        3,
        "{connections:?}"
    );
    assert!(version(&runtime, &shared).starts_with("-|"));
    assert!(version(&runtime, &first).starts_with("token-a|"));
    assert!(version(&runtime, &second).starts_with("token-b|"));
    runtime.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn the_hosts_environment_replaces_the_inherited_one() {
    let runtime = AgentRuntime::default();
    let inherited = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert_eq!(version(&runtime, &inherited), "-|home");

    let lease = runtime
        .acquire(AcpLaunch {
            environment: Some(LaunchEnvironment::new([(
                OsString::from("SVODE_PROBE"),
                OsString::from("login-shell"),
            )])),
            ..sh_agent(&[])
        })
        .await
        .unwrap();
    // HOME of the test process does not reach the agent.
    assert_eq!(version(&runtime, &lease), "login-shell|");
    assert_eq!(
        format!(
            "{:?}",
            LaunchEnvironment::new([(OsString::from("KEY"), OsString::from("secret"))])
        ),
        "LaunchEnvironment(1 variables)"
    );
    runtime.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_connection_closes_after_idle_once_no_lease_holds_it() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        connection_idle: Duration::from_millis(60),
        ..RuntimeConfig::default()
    });
    let lease = runtime.acquire(sh_agent(&[])).await.unwrap();
    let id = lease.connection();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(lease.is_open());

    drop(lease);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
    // The next boundary starts the agent again.
    let lease = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert_ne!(lease.connection(), id);
    assert!(lease.is_open());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_session_open_in_a_surface_keeps_its_connection_past_idle() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        connection_idle: Duration::from_millis(60),
        ..RuntimeConfig::default()
    });
    let (id, key, _agent) = session(&runtime).await;
    let subscription = runtime.subscribe(&key).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Ready
    );

    drop(subscription);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_check_closes_the_connection_it_started_and_keeps_one_still_needed() {
    let runtime = AgentRuntime::default();
    let AgentCheck::Ready { agent } = runtime.check(sh_agent(&[])).await else {
        panic!("the agent starts");
    };
    assert_eq!(agent.name.as_deref(), Some("sh"));
    assert!(agent.capabilities.list_sessions);
    assert!(runtime.catalog_connections().is_empty());
    assert!(
        runtime
            .inner
            .connections
            .lock()
            .unwrap()
            .values()
            .all(|connection| !connection.is_open())
    );

    let lease = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert!(matches!(
        runtime.check(sh_agent(&[])).await,
        AgentCheck::Ready { .. }
    ));
    assert!(lease.is_open());
    runtime.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_start_is_a_check_outcome_and_leaves_no_process() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        request_timeout: Duration::from_millis(200),
        ..RuntimeConfig::default()
    });
    let exiting = AcpLaunch {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), "echo 'adapter crashed' >&2; exit 3".into()],
        cwd: std::env::temp_dir(),
        ..launch()
    };
    let AgentCheck::FailedToStart { message } = runtime.check(exiting).await else {
        panic!("the agent fails to start");
    };
    assert!(message.contains("adapter crashed"), "{message}");

    let hung = AcpLaunch {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), "cat > /dev/null".into()],
        cwd: std::env::temp_dir(),
        ..launch()
    };
    let error = runtime.acquire(hung).await.unwrap_err();
    let AgentRuntimeError::Initialize { connection, .. } = error else {
        panic!("expected an initialize failure, got {error:?}");
    };
    assert_eq!(
        runtime.connection_status(connection).unwrap().state,
        ConnectionState::Closed
    );
}

/// `sh_agent` that first leaves a `sleep` running in its process group and
/// writes `<agent pid> <sleep pid>` to `$SVODE_TREE` (DF-218).
#[cfg(unix)]
fn tree_agent(pids: &Path) -> AcpLaunch {
    let mut launch = sh_agent(&[("SVODE_TREE", pids.to_str().unwrap())]);
    launch.args[1] = format!(
        "sleep 600 & echo \"$$ $!\" > \"$SVODE_TREE\"\n{}",
        launch.args[1]
    );
    launch
}

/// The agent and descendant pids a `tree_agent` wrote.
#[cfg(unix)]
async fn tree_pids(pids: &Path) -> (u32, u32) {
    for _ in 0..250 {
        if let Ok(text) = std::fs::read_to_string(pids)
            && let Some((agent, descendant)) = text.trim().split_once(' ')
        {
            return (agent.parse().unwrap(), descendant.parse().unwrap());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the agent writes its pids");
}

/// The agent is reaped by its connection, not left a zombie, and its
/// descendant ends with it.
#[cfg(unix)]
async fn assert_tree_ended((agent, descendant): (u32, u32)) {
    assert!(!probes::exists(agent), "the agent was not waited for");
    assert!(
        probes::ends(descendant).await,
        "the descendant of the agent still runs"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_idle_connection_ends_the_agent_with_its_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::new(RuntimeConfig {
        connection_idle: Duration::from_millis(60),
        ..RuntimeConfig::default()
    });
    let lease = runtime.acquire(tree_agent(&pids)).await.unwrap();
    let id = lease.connection();
    let tree = tree_pids(&pids).await;
    assert!(probes::exists(tree.0) && probes::exists(tree.1));

    drop(lease);
    for _ in 0..250 {
        if runtime.connection_status(id).unwrap().state == ConnectionState::Closed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
    assert_tree_ended(tree).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_check_ends_the_agent_it_started_with_its_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::default();
    assert!(matches!(
        runtime.check(tree_agent(&pids)).await,
        AgentCheck::Ready { .. }
    ));
    assert_tree_ended(tree_pids(&pids).await).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_initialize_ends_the_agent_with_its_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    // Fail only after the child has started and the fixture has recorded
    // both pids. A short timeout can kill the shell before its first write.
    let script = r#"sleep 600 & echo "$$ $!" > "$SVODE_TREE"
IFS= read -r line || exit 1
id=${line#'{"id":'}; id=${id%%,*}
printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture refused initialize"}}\n' "$id"
wait"#;
    let refusing = AcpLaunch {
        args: vec!["-c".into(), script.into()],
        ..tree_agent(&pids)
    };
    let runtime = AgentRuntime::default();
    let error = runtime.acquire(refusing).await.unwrap_err();
    assert!(
        matches!(&error, AgentRuntimeError::Initialize { message, .. }
            if message.contains("fixture refused initialize")),
        "{error:?}"
    );
    assert_tree_ended(tree_pids(&pids).await).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_ends_the_agents_with_their_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::default();
    let _lease = runtime.acquire(tree_agent(&pids)).await.unwrap();
    let tree = tree_pids(&pids).await;
    runtime.shutdown().await;
    assert_tree_ended(tree).await;
}

/// The synchronous kill reaches the agent and its descendant while a task
/// holds the lock of the agent process; the connection then closes and
/// reaps the agent once the lock is free (DF-365 R4).
#[cfg(unix)]
#[tokio::test]
async fn killing_the_process_trees_ends_the_agents_with_their_descendants_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::default();
    let lease = runtime.acquire(tree_agent(&pids)).await.unwrap();
    let id = lease.connection();
    let (agent, descendant) = tree_pids(&pids).await;
    let connection = runtime.connection(id).unwrap();
    let (held, is_held) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _process = connection.process.lock().await;
        held.send(()).unwrap();
        let _ = released.await;
    });
    is_held.await.unwrap();

    let started = std::time::Instant::now();
    runtime.kill_process_trees();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(
        probes::ends(descendant).await,
        "the descendant of the agent still runs"
    );

    release.send(()).unwrap();
    holder.await.unwrap();
    for _ in 0..250 {
        if runtime.connection_status(id).unwrap().state == ConnectionState::Closed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
    assert_tree_ended((agent, descendant)).await;
    // The agent leads its own group.
    assert!(probes::group_ends(agent).await);
    drop(lease);
}

/// An agent that leaves a `sleep` running in its process group, without
/// its pipes, writes `<agent pid> <sleep pid>` to `$SVODE_TREE`, answers
/// `initialize` and then runs `then` (DF-218).
#[cfg(unix)]
fn tree_agent_then(pids: &Path, then: &str) -> AcpLaunch {
    let script = format!(
        r#"/bin/sh -c ': > "$SVODE_TREE.descendant-ready"; exec sleep 600' </dev/null >/dev/null 2>&1 & echo "$$ $!" > "$SVODE_TREE"
IFS= read -r line; id=${{line#'{{"id":'}}; id=${{id%%,*}}
printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"sessionCapabilities":{{"list":{{}}}}}},"agentInfo":{{"name":"sh","version":"1"}}}}}}\n' "$id"
{then}"#
    );
    AcpLaunch {
        args: vec!["-c".into(), script],
        ..tree_agent(pids)
    }
}

/// Waits until the connection is `closed`.
#[cfg(unix)]
async fn closed(runtime: &AgentRuntime, id: ConnectionId) {
    for _ in 0..250 {
        if runtime.connection_status(id).unwrap().state == ConnectionState::Closed {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the connection does not close");
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_that_exits_is_waited_for_and_its_descendants_end() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::default();
    let lease = runtime
        .acquire(tree_agent_then(&pids, "exit 0"))
        .await
        .unwrap();
    let tree = tree_pids(&pids).await;
    // The lease still holds the connection: its end is the agent's own.
    closed(&runtime, lease.connection()).await;
    assert_tree_ended(tree).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_that_stops_reading_is_ended_with_its_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::new(RuntimeConfig {
        list: ListBounds {
            timeout: Duration::from_millis(200),
            ..ListBounds::default()
        },
        ..RuntimeConfig::default()
    });
    let lease = runtime
        .acquire(tree_agent_then(
            &pids,
            r#"exec 0<&-; : > "$SVODE_TREE.closed"; wait"#,
        ))
        .await
        .unwrap();
    let id = lease.connection();
    let tree = tree_pids(&pids).await;
    // The parent's close marker alone is not sufficient: a newly forked
    // descendant can still hold an inherited input pipe until it has installed
    // its redirections and executed. Wait for both before writing the request.
    let input_closed = dir.path().join("pids.closed");
    let descendant_ready = dir.path().join("pids.descendant-ready");
    for _ in 0..250 {
        if input_closed.exists() && descendant_ready.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(input_closed.exists(), "the agent closes its input");
    assert!(
        descendant_ready.exists(),
        "the descendant redirects its pipes"
    );
    // Its output stays open; the write into its closed input fails, and the
    // next request finds the connection gone.
    assert_eq!(
        runtime.list_sessions(id).await.unwrap_err(),
        AgentRuntimeError::Timeout
    );
    let connection = runtime.connection(id).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        connection.rpc.wait_for_writer_exit(),
    )
    .await
    .expect("the writer exits after the peer closes its input");
    assert_eq!(
        runtime.list_sessions(id).await.unwrap_err(),
        AgentRuntimeError::ConnectionClosed
    );
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
    assert_tree_ended(tree).await;
}

/// Shell lines that leave a silent `sleep` holding the agent's stdin,
/// stdout and stderr and end the agent's root (DF-218 R2).
#[cfg(unix)]
const ROOT_EXITS_ON_ITS_PIPES: &str = "exec 3<&0; sleep 600 <&3 3<&- & exit 0";

/// `sh_agent` whose root, on a prompt, writes `<agent pid> <sleep pid>` to
/// `$SVODE_TREE` and runs `ROOT_EXITS_ON_ITS_PIPES` without answering.
#[cfg(unix)]
fn root_exit_agent(pids: &Path) -> AcpLaunch {
    let mut launch = sh_agent(&[("SVODE_TREE", pids.to_str().unwrap())]);
    launch.args[1] = launch.args[1].replace(
        "  esac",
        r#"    *'"method":"session/prompt"'*) exec 3<&0; sleep 600 <&3 3<&- & echo "$$ $!" > "$SVODE_TREE"; exit 0;;
  esac"#,
    );
    launch
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_whose_root_exits_while_a_descendant_holds_its_pipes_closes_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let runtime = AgentRuntime::default();
    let lease = runtime.acquire(root_exit_agent(&pids)).await.unwrap();
    let id = lease.connection();
    let key = runtime
        .new_session(id, Path::new("/project"), &[])
        .await
        .unwrap();
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let tree = tree_pids(&pids).await;

    // No EOF comes and the lease and the turn keep the connection from
    // idling: only the exit of the root ends the turn.
    follow(&mut subscription, idle).await;
    assert_eq!(subscription.snapshot.connection, ConnectionState::Closed);
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Interrupted)
    );
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Closed
    );
    assert_tree_ended(tree).await;
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("again")]),
        Err(AgentRuntimeError::ConnectionClosed)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_root_that_exits_during_initialize_reports_its_stderr_while_a_descendant_holds_its_pipes()
{
    let runtime = AgentRuntime::default();
    let started = Instant::now();
    let AgentCheck::FailedToStart { message } = runtime
        .check(AcpLaunch {
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                format!("echo 'adapter crashed' >&2; {ROOT_EXITS_ON_ITS_PIPES}"),
            ],
            cwd: std::env::temp_dir(),
            ..launch()
        })
        .await
    else {
        panic!("the agent fails to start");
    };
    assert!(message.contains("adapter crashed"), "{message}");
    // Closed by the exit, not by the request timeout.
    assert!(
        message.contains(&AgentRuntimeError::ConnectionClosed.to_string()),
        "{message}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[cfg(unix)]
#[tokio::test]
async fn closed_connections_keep_their_state_but_no_process_tasks_or_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::new(RuntimeConfig {
        // Exercise idle closure after acquisition, not an initialization
        // racing the deliberately short maintenance timer under test load.
        connection_idle: Duration::from_millis(750),
        request_timeout: Duration::from_millis(500),
        ..RuntimeConfig::default()
    });
    let crashing = AcpLaunch {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), "echo 'adapter crashed' >&2; exit 3".into()],
        cwd: std::env::temp_dir(),
        ..launch()
    };
    let mut ids = Vec::new();
    for cycle in 0..3 {
        // Idle after the boundary that needed it is gone.
        let lease = runtime
            .acquire(tree_agent(&dir.path().join(format!("idle-{cycle}"))))
            .await
            .unwrap();
        ids.push(lease.connection());
        drop(lease);
        closed(&runtime, ids[ids.len() - 1]).await;
        // A check.
        assert!(matches!(
            runtime.check(sh_agent(&[])).await,
            AgentCheck::Ready { .. }
        ));
        // The agent's own exit.
        let lease = runtime
            .acquire(tree_agent_then(
                &dir.path().join(format!("exit-{cycle}")),
                "exit 0",
            ))
            .await
            .unwrap();
        ids.push(lease.connection());
        closed(&runtime, lease.connection()).await;
        // The exit of its root while a descendant holds its pipes.
        let lease = runtime
            .acquire(tree_agent_then(
                &dir.path().join(format!("root-exit-{cycle}")),
                ROOT_EXITS_ON_ITS_PIPES,
            ))
            .await
            .unwrap();
        ids.push(lease.connection());
        closed(&runtime, lease.connection()).await;
        // An explicit close.
        let lease = runtime.acquire(sh_agent(&[])).await.unwrap();
        ids.push(lease.connection());
        runtime.close_connection(lease.connection()).await.unwrap();
        // A failed start keeps its reason.
        let AgentCheck::FailedToStart { message } = runtime.check(crashing.clone()).await else {
            panic!("the agent fails to start");
        };
        assert!(message.contains("adapter crashed"), "{message}");
    }

    let connections: Vec<_> = runtime
        .inner
        .connections
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    assert_eq!(connections.len(), 18);
    for connection in &connections {
        assert!(!connection.is_open());
        assert!(connection.process.lock().await.is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        // The I/O tasks end once aborted, the stderr reader at EOF.
        while !(connection.rpc.released() && Arc::strong_count(&connection.stderr) == 1) {
            assert!(
                Instant::now() < deadline,
                "a closed connection of {} holds its pipes",
                connection.agent
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    // What a closed connection reports stays.
    for id in ids {
        let status = runtime.connection_status(id).unwrap();
        assert_eq!(status.state, ConnectionState::Closed);
        assert_eq!(status.agent.unwrap().name.as_deref(), Some("sh"));
    }
}

/// Claude Code `ExitPlanMode` in the shape `claude-agent-acp` 0.85.0 sends
/// to a client that is not AIR (`permissions/presentation.js`,
/// `tool-calls/reporters/interaction.js`, `permissions/options/tools.js`): the
/// whole tool call again with the plan as its content.
fn plan_approval(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "toolu_plan",
                "name": "ExitPlanMode",
                "status": "pending",
                "rawInput": { "plan": "1. Add the test\n2. Fix the bug" },
                "title": "Approve Plan",
                "kind": "switch_mode",
                "content": [{ "type": "content", "content": { "type": "text", "text": "1. Add the test\n2. Fix the bug" } }]
            },
            "options": [
                { "optionId": "exit-plan-clear-auto", "name": "Yes, clear context (12% used) and use auto mode", "kind": "allow_always" },
                { "optionId": "exit-plan-auto", "name": "Yes, and use auto mode", "kind": "allow_always" },
                { "optionId": "exit-plan-default", "name": "Yes, manually approve edits", "kind": "allow_once" },
                { "optionId": "reject", "name": "No, keep planning", "kind": "reject_once" }
            ]
        }
    })
}

#[tokio::test]
async fn a_permission_names_its_tool_call_and_its_fields_merge_into_that_item() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn(&runtime).await;
    agent.send(plan_approval(json!("perm-plan"))).await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.tool_call_id.as_deref(), Some("toolu_plan"));
    assert_eq!(pending.title, "Approve Plan");

    // The request created the item of its tool call, carrying the subject.
    let item = subscription
        .snapshot
        .items
        .iter()
        .find(|item| item.id == "toolu_plan")
        .unwrap();
    assert_eq!(
        item.kind,
        ItemKind::ToolCall {
            tool: ToolKind::SwitchMode,
            media: Vec::new(),
            locations: Vec::new(),
            mcp_calls: Vec::new(),
        }
    );
    assert_eq!(item.summary, "Approve Plan");
    assert_eq!(
        runtime.detail(&key, "toolu_plan"),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "1. Add the test\n2. Fix the bug".into()
            }]
        }
    );
    let at = subscription
        .snapshot
        .items
        .iter()
        .position(|item| item.id == "toolu_plan")
        .unwrap();

    // A later update of the call lands in the same item.
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "toolu_plan", "status": "completed" }),
        )
        .await;
    runtime
        .answer(&key, &pending.id, option("exit-plan-default"))
        .unwrap();
    agent.recv().await;
    follow(&mut subscription, |snapshot| {
        snapshot
            .items
            .iter()
            .any(|item| item.id == "toolu_plan" && item.status == Some(ItemStatus::Completed))
            && snapshot.items.iter().any(|item| item.id == pending.id)
    })
    .await;
    let items = &subscription.snapshot.items;
    assert_eq!(items[at].id, "toolu_plan");
    assert_eq!(
        items.iter().filter(|item| item.id == "toolu_plan").count(),
        1
    );
}

/// Codex plan review in the shape `codex-acp` 2.1.1 sends
/// (`PlanReviewReporter`): a new tool call of its own without content; the
/// plan itself came as an agent message.
#[tokio::test]
async fn a_permission_for_a_new_tool_call_creates_its_item() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn(&runtime).await;
    agent
        .send(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": {
                    "toolCallId": "plan-review:item_7",
                    "kind": "switch_mode",
                    "status": "pending",
                    "title": "Implement this plan?",
                    "rawInput": { "plan": "1. Add the test" }
                },
                "options": [
                    { "optionId": "implement_plan", "name": "Yes, implement this plan", "kind": "allow_once" },
                    { "optionId": "revise_plan", "name": "No, and tell Codex what to do differently", "kind": "reject_once" }
                ]
            }
        }))
        .await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.tool_call_id.as_deref(), Some("plan-review:item_7"));
    let item = subscription
        .snapshot
        .items
        .iter()
        .find(|item| item.id == "plan-review:item_7")
        .unwrap();
    assert_eq!(item.summary, "Implement this plan?");
    assert_eq!(item.status, Some(ItemStatus::Pending));
    assert_eq!(
        runtime.detail(&key, "plan-review:item_7"),
        DetailOutcome::Unavailable {
            reason: UnavailableReason::NotProvided
        }
    );
}

#[tokio::test]
async fn resolved_requests_stay_in_the_timeline_with_their_outcome() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, prompt) = start_turn(&runtime).await;
    agent.send(permission(json!("perm-1"))).await;
    let answered = until_pending(&mut subscription).await;
    runtime.answer(&key, &answered.id, option("allow")).unwrap();
    agent.recv().await;

    agent.send(json!({
        "jsonrpc": "2.0",
        "id": "q-1",
        "method": "elicitation/create",
        "params": {
            "sessionId": "s1",
            "mode": "form",
            "message": "Which branch?",
            "requestedSchema": { "type": "object", "properties": { "branch": { "type": "string" } } }
        }
    }))
    .await;
    follow(&mut subscription, |snapshot| {
        snapshot
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id != answered.id)
    })
    .await;
    let declined = subscription.snapshot.pending.clone().unwrap();
    runtime
        .answer(&key, &declined.id, InteractionAnswer::Decline)
        .unwrap();
    agent.recv().await;

    agent.send(permission(json!("perm-2"))).await;
    follow(&mut subscription, |snapshot| {
        snapshot
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id != declined.id)
    })
    .await;
    let cancelled = subscription.snapshot.pending.clone().unwrap();
    runtime.cancel(&key).unwrap();
    agent.recv().await;
    agent.expect("session/cancel").await;
    agent
        .reply(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    follow(&mut subscription, idle).await;

    let record = |id: &str| {
        subscription
            .snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        record(&answered.id).kind,
        ItemKind::Interaction {
            request: InteractionKind::Permission,
            state: InteractionState::Answered,
            tool_call_id: Some("t1".into()),
            option: Some("Allow".into()),
            declined: false,
        }
    );
    assert_eq!(record(&answered.id).summary, "Run npm test");
    assert_eq!(
        record(&declined.id).kind,
        ItemKind::Interaction {
            request: InteractionKind::Question,
            state: InteractionState::Answered,
            tool_call_id: None,
            option: None,
            declined: true,
        }
    );
    assert!(matches!(
        record(&cancelled.id).kind,
        ItemKind::Interaction {
            state: InteractionState::Cancelled,
            ..
        }
    ));
    // After a reload the records are there and nothing is pending.
    let reloaded = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(reloaded.pending, None);
    assert_eq!(reloaded.items, subscription.snapshot.items);
}

async fn start_turn_of(
    runtime: &AgentRuntime,
    agent: &str,
) -> (SessionKey, ScriptedAgent, SessionSubscription, Value) {
    let (id, mut agent) = attached_with(runtime, &agent_launch(agent));
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    let subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    (key, agent, subscription, prompt)
}

const CODEX_COMMAND: &str = "touch qa47-probe.txt";

/// A Codex request to run a command in the shape `codex-acp` 2.1.1 sends to
/// a client that is not AIR (`CommandReporter.permission`,
/// `applyStandardFields`): a title after the kind of command and the
/// command, without its shell, only in `rawInput`.
fn codex_command_permission(id: Value, title: &str, raw_input: Value, content: &[Value]) -> Value {
    let mut tool_call = json!({
        "toolCallId": "call_1",
        "kind": "execute",
        "status": "pending",
        "title": title,
        "rawInput": raw_input
    });
    if !content.is_empty() {
        tool_call["content"] = json!(content);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "toolCall": tool_call,
            "options": [
                { "optionId": "allow_once", "name": "Yes, proceed", "kind": "allow_once" },
                { "optionId": "accept_execpolicy_amendment", "name": format!("Yes, and don't ask again for commands that start with `{CODEX_COMMAND}`"), "kind": "allow_always" },
                { "optionId": "decline", "name": "No, continue without running it", "kind": "reject_once" },
                { "optionId": "cancel", "name": "No, and tell Codex what to do differently", "kind": "reject_once" }
            ]
        }
    })
}

/// The start of a Codex command (`commandActionFacts` of an unknown
/// action): the command as its title and a terminal.
fn codex_command_start() -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_1",
        "kind": "execute",
        "title": CODEX_COMMAND,
        "status": "in_progress",
        "content": [{ "type": "terminal", "terminalId": "call_1" }],
        "rawInput": { "command": format!("/bin/zsh -lc '{CODEX_COMMAND}'"), "cwd": "/project" },
        "_meta": { "terminal_info": { "cwd": "/project", "terminal_id": "call_1" } }
    })
}

/// The end of a Codex command: a status without a title.
fn codex_command_end(status: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call_1",
        "status": status,
        "_meta": { "terminal_exit": { "exit_code": 0, "signal": null, "terminal_id": "call_1" } }
    })
}

fn summary_of(snapshot: &SessionSnapshot, id: &str) -> String {
    snapshot
        .items
        .iter()
        .find(|item| item.id == id)
        .unwrap()
        .summary
        .clone()
}

fn has_status(snapshot: &SessionSnapshot, id: &str, status: ItemStatus) -> bool {
    snapshot
        .items
        .iter()
        .any(|item| item.id == id && item.status == Some(status))
}

#[tokio::test]
async fn a_codex_request_for_a_command_not_started_names_the_command_through_its_start() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn_of(&runtime, "codex").await;
    agent
        .send(codex_command_permission(
            json!(0),
            "Run command",
            json!({ "command": CODEX_COMMAND, "cwd": "/project" }),
            &[],
        ))
        .await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.title, CODEX_COMMAND);
    assert_eq!(summary_of(&subscription.snapshot, "call_1"), CODEX_COMMAND);

    runtime
        .answer(&key, &pending.id, option("allow_once"))
        .unwrap();
    agent.recv().await;
    agent.update("s1", codex_command_start()).await;
    agent.update("s1", codex_command_end("completed")).await;
    follow(&mut subscription, |snapshot| {
        has_status(snapshot, "call_1", ItemStatus::Completed)
            && snapshot.items.iter().any(|item| item.id == pending.id)
    })
    .await;
    assert_eq!(summary_of(&subscription.snapshot, "call_1"), CODEX_COMMAND);
    assert_eq!(
        summary_of(&subscription.snapshot, &pending.id),
        CODEX_COMMAND
    );
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.items,
        subscription.snapshot.items
    );
}

#[tokio::test]
async fn a_declined_codex_command_keeps_the_command_in_its_row_and_record() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn_of(&runtime, "codex").await;
    agent
        .send(codex_command_permission(
            json!(0),
            "Run command",
            json!({ "command": CODEX_COMMAND, "cwd": "/project" }),
            &[],
        ))
        .await;
    let pending = until_pending(&mut subscription).await;
    runtime
        .answer(&key, &pending.id, option("decline"))
        .unwrap();
    agent.recv().await;
    agent.update("s1", codex_command_end("failed")).await;
    follow(&mut subscription, |snapshot| {
        has_status(snapshot, "call_1", ItemStatus::Failed)
            && snapshot.items.iter().any(|item| item.id == pending.id)
    })
    .await;
    assert_eq!(summary_of(&subscription.snapshot, "call_1"), CODEX_COMMAND);
    assert_eq!(
        summary_of(&subscription.snapshot, &pending.id),
        CODEX_COMMAND
    );
}

#[tokio::test]
async fn a_codex_request_for_a_started_command_keeps_its_command_and_terminal() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn_of(&runtime, "codex").await;
    agent.update("s1", codex_command_start()).await;
    agent
        .send(codex_command_permission(
            json!(0),
            "Run command",
            json!({ "command": CODEX_COMMAND, "cwd": "/project" }),
            &[],
        ))
        .await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.title, CODEX_COMMAND);
    assert_eq!(summary_of(&subscription.snapshot, "call_1"), CODEX_COMMAND);
    let terminal = DetailOutcome::Available {
        blocks: vec![DetailBlock::Terminal {
            terminal_id: "call_1".into(),
        }],
    };
    assert_eq!(runtime.detail(&key, "call_1"), terminal);

    runtime
        .answer(&key, &pending.id, option("allow_once"))
        .unwrap();
    agent.recv().await;
    agent.update("s1", codex_command_end("completed")).await;
    follow(&mut subscription, |snapshot| {
        has_status(snapshot, "call_1", ItemStatus::Completed)
            && snapshot.items.iter().any(|item| item.id == pending.id)
    })
    .await;
    assert_eq!(summary_of(&subscription.snapshot, "call_1"), CODEX_COMMAND);
    assert_eq!(
        summary_of(&subscription.snapshot, &pending.id),
        CODEX_COMMAND
    );
    assert_eq!(runtime.detail(&key, "call_1"), terminal);
}

#[tokio::test]
async fn a_codex_network_request_names_its_command_and_keeps_the_access_in_detail() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, _prompt) = start_turn_of(&runtime, "codex").await;
    agent
        .send(codex_command_permission(
            json!(0),
            "https network access to example.com",
            json!({ "command": "curl -sI https://example.com", "cwd": "/project", "url": "https://example.com" }),
            &[json!({ "type": "content", "content": { "type": "text", "text": "https access to example.com" } })],
        ))
        .await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(pending.title, "curl -sI https://example.com");
    assert_eq!(
        summary_of(&subscription.snapshot, "call_1"),
        "curl -sI https://example.com"
    );
    assert_eq!(
        runtime.detail(&key, "call_1"),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "https access to example.com".into()
            }]
        }
    );
}

#[tokio::test]
async fn a_finished_turn_carries_its_duration_and_each_turn_its_own_plan() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, prompt) = start_turn(&runtime).await;
    let first = subscription.snapshot.turn.turn_id.clone();
    let first = match first {
        Some(turn) => turn,
        None => {
            follow(&mut subscription, |snapshot| {
                snapshot.turn.turn_id.is_some()
            })
            .await;
            subscription.snapshot.turn.turn_id.clone().unwrap()
        }
    };
    let plan = |status: &str| json!({ "sessionUpdate": "plan", "entries": [{ "content": "Step", "priority": "high", "status": status }] });
    agent.update("s1", plan("pending")).await;
    agent.update("s1", agent_chunk("working")).await;
    agent.update("s1", plan("completed")).await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;

    let items = subscription.snapshot.items.clone();
    let plans: Vec<_> = items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Plan { .. }))
        .collect();
    assert_eq!(
        plans.len(),
        1,
        "a later plan replaces the turn's plan in place"
    );
    assert!(matches!(
        &plans[0].kind,
        ItemKind::Plan { entries } if entries[0].status == crate::activity::PlanEntryStatus::Completed
    ));
    let plan_at = items
        .iter()
        .position(|item| item.id == format!("plan:{first}"));
    let message_at = items
        .iter()
        .position(|item| matches!(item.kind, ItemKind::AgentMessage { .. }));
    assert!(plan_at < message_at, "the plan keeps its first place");
    assert!(items.iter().any(|item| matches!(
        item.kind,
        ItemKind::TurnOutcome {
            reason: StopReason::EndTurn,
            duration_ms: Some(_)
        }
    )));

    runtime.prompt(&key, &[PromptPart::text("again")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent.update("s1", plan("in_progress")).await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, |snapshot| {
        idle(snapshot)
            && snapshot
                .items
                .iter()
                .filter(|item| matches!(item.kind, ItemKind::Plan { .. }))
                .count()
                == 2
    })
    .await;
}

#[tokio::test]
async fn a_created_session_is_listed_from_its_first_prompt_while_the_runtime_drives_it() {
    let runtime = AgentRuntime::default();
    let (connection, key, mut agent) = session(&runtime).await;
    let mut changes = runtime.catalog_changes();
    assert!(
        runtime.sessions().is_empty(),
        "a session without a prompt is not in the catalogue"
    );

    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime
        .prompt(
            &key,
            &[PromptPart::text("\n  Fix the login bug\nthen run tests")],
        )
        .unwrap();
    assert_eq!(changes.recv().await.unwrap().agent, "scripted");
    let listed = runtime.sessions();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, key);
    assert_eq!(listed[0].cwd, PathBuf::from("/project"));
    assert_eq!(listed[0].title.as_deref(), Some("Fix the login bug"));
    assert_eq!(listed[0].status.state, SessionState::Running);

    let prompt = agent.expect("session/prompt").await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "session_info_update", "title": "Login bug" }),
        )
        .await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.title.as_deref() == Some("Login bug")
    })
    .await;
    let listed = runtime.sessions();
    assert_eq!(listed[0].title.as_deref(), Some("Login bug"));
    assert_eq!(
        listed[0].status.state,
        SessionState::Idle {
            stop_reason: Some(StopReason::EndTurn)
        }
    );

    runtime.close_connection(connection).await.unwrap();
    assert!(
        runtime.sessions().is_empty(),
        "a session the runtime no longer drives leaves the runtime catalogue"
    );
}

#[tokio::test]
async fn a_created_session_is_listed_with_the_time_of_its_first_prompt() {
    let runtime = AgentRuntime::default();
    let (_connection, key, _agent) = session(&runtime).await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    let before = SystemTime::now();
    runtime.prompt(&key, &[PromptPart::text("Fix")]).unwrap();
    let listed = runtime.sessions();
    let accepted = listed[0].last_turn_at.expect("the prompt is a turn");
    assert!(accepted >= before && accepted <= SystemTime::now());
    assert!(listed[0].started_at < before, "creation is no turn");
}

#[tokio::test]
async fn an_opened_session_moves_its_catalogue_time_only_with_its_turns() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s1", false);
    let mut agent = reopened(
        &runtime,
        &launch(),
        &key,
        vec![user_chunk("Read the plan"), agent_chunk("Done")],
    )
    .await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    let turn_at = |runtime: &AgentRuntime| runtime.sessions()[0].last_turn_at;
    assert_eq!(turn_at(&runtime), None, "opening and replay are no turn");

    let mut update = mode_settings("read-only");
    let options = update["configOptions"].take();
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "config_option_update", "configOptions": options }),
        )
        .await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "agent" }),
        )
        .await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "usage_update", "used": 100, "size": 1000 }),
        )
        .await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "session_info_update", "title": "Plan" }),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot.title.as_deref() == Some("Plan")
    })
    .await;
    let mut confirmed = mode_settings("agent");
    confirmed.as_object_mut().unwrap().remove("sessionId");
    confirmed.as_object_mut().unwrap().remove("modes");
    let auto = approval("agent");
    let (changed, ()) = tokio::join!(runtime.set_setting(&key, &auto), async {
        let set = agent.expect("session/set_config_option").await;
        agent.reply(&set, confirmed).await;
    });
    assert_eq!(changed, Ok(()));
    assert_eq!(
        turn_at(&runtime),
        None,
        "settings, mode, usage and title outside a turn are no turn"
    );

    let before = SystemTime::now();
    let turn = runtime.prompt(&key, &[PromptPart::text("Go on")]).unwrap();
    let accepted = turn_at(&runtime).expect("the accepted prompt moves the time");
    assert!(accepted >= before);
    let prompt = agent.expect("session/prompt").await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    agent.update("s1", agent_chunk("Working")).await;
    follow(&mut subscription, |snapshot| {
        snapshot.items.iter().any(|item| {
            item.turn_id.as_deref() == Some(turn.as_str())
                && matches!(item.kind, ItemKind::AgentMessage { .. })
        })
    })
    .await;
    let working = turn_at(&runtime).unwrap();
    assert!(working > accepted, "the agent's work in the turn moves it");
    tokio::time::sleep(Duration::from_millis(10)).await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
    })
    .await;
    let ended = turn_at(&runtime).unwrap();
    assert!(ended > working, "the end of the turn moves it");

    tokio::time::sleep(Duration::from_millis(10)).await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "usage_update", "used": 200, "size": 1000 }),
        )
        .await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "session_info_update", "title": "Plan done" }),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot.title.as_deref() == Some("Plan done")
    })
    .await;
    assert_eq!(turn_at(&runtime), Some(ended), "after the turn it stays");
}

#[tokio::test]
async fn updates_sent_before_the_answer_land_in_the_turn_before_it_ends() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut subscription, prompt) = start_turn(&runtime).await;
    let turn = subscription.snapshot.turn.turn_id.clone();
    for index in 0..200 {
        agent.update("s1", agent_chunk(&format!("{index} "))).await;
    }
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "session_info_update", "title": "Counting" }),
        )
        .await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    let deltas = follow(&mut subscription, idle).await;
    let ended = deltas
        .iter()
        .position(
            |delta| matches!(&delta.change, Change::Turn(state) if state.phase == TurnPhase::None),
        )
        .unwrap();
    assert!(
        deltas[ended..]
            .iter()
            .all(|delta| !matches!(delta.change, Change::Item(_) | Change::Title(_))),
        "nothing of the turn arrives after it ended"
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.title.as_deref(), Some("Counting"));
    let message = snapshot
        .items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AgentMessage { .. }))
        .unwrap();
    assert!(message.summary.ends_with("199 "));
    assert_eq!(message.turn_id, turn.or(snapshot.turn.turn_id.clone()));
}

#[tokio::test]
async fn a_prompt_sends_text_and_links_in_order_and_an_image_only_to_an_agent_declaring_images() {
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.md");
    let shot = dir.path().join("shot.png");
    std::fs::write(&note, "# Note").unwrap();
    std::fs::write(&shot, [137, 80, 78, 71]).unwrap();
    let parts = [
        PromptPart::text("Compare "),
        PromptPart::File {
            path: note.clone(),
            name: "note.md".into(),
        },
        PromptPart::text(" with "),
        PromptPart::File {
            path: shot.clone(),
            name: "shot.png".into(),
        },
    ];
    for images in [true, false] {
        let runtime = AgentRuntime::default();
        let (id, mut agent) = attached(&runtime);
        let (key, ()) = tokio::join!(
            async {
                runtime
                    .new_session(id, Path::new("/project"), &[])
                    .await
                    .unwrap()
            },
            agent.open_session_declaring(json!({ "promptCapabilities": { "image": images } }))
        );
        let turn = runtime.prompt(&key, &parts).unwrap();
        let prompt = agent.expect("session/prompt").await;
        let types: Vec<&str> = prompt["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect();
        let shot_uri = crate::prompt::file_uri(&shot);
        if images {
            assert_eq!(
                types,
                ["text", "resource_link", "text", "resource_link", "image"]
            );
            assert_eq!(
                prompt["params"]["prompt"][4],
                json!({ "type": "image", "mimeType": "image/png", "data": "iVBORw==", "uri": shot_uri })
            );
        } else {
            assert_eq!(types, ["text", "resource_link", "text", "resource_link"]);
        }
        assert_eq!(
            prompt["params"]["prompt"][1],
            json!({ "type": "resource_link", "uri": crate::prompt::file_uri(&note), "name": "note.md" })
        );
        assert_eq!(
            prompt["params"]["prompt"][3],
            json!({ "type": "resource_link", "uri": shot_uri, "name": "shot.png", "mimeType": "image/png" })
        );

        let snapshot = runtime.subscribe(&key).unwrap().snapshot;
        let message = snapshot
            .items
            .iter()
            .find(|item| item.id == format!("user:{turn}"))
            .unwrap();
        assert_eq!(message.summary, "Compare @note.md with @shot.png");
        assert_eq!(
            message.kind,
            ItemKind::UserMessage {
                segments: vec![
                    MessageSegment::Text {
                        text: "Compare ".into()
                    },
                    MessageSegment::Link {
                        uri: crate::prompt::file_uri(&note),
                        name: "note.md".into()
                    },
                    MessageSegment::Text {
                        text: " with ".into()
                    },
                    MessageSegment::Link {
                        uri: shot_uri,
                        name: "shot.png".into()
                    },
                ]
            }
        );
    }
}

#[tokio::test]
async fn a_prompt_linking_a_missing_file_is_refused_without_a_prompt_or_a_turn() {
    let runtime = AgentRuntime::default();
    let (_id, key, mut agent) = session(&runtime).await;
    let missing = std::env::temp_dir().join("svode-missing-attachment.md");
    let refused = runtime.prompt(
        &key,
        &[
            PromptPart::text("Read "),
            PromptPart::File {
                path: missing.clone(),
                name: "gone.md".into(),
            },
        ],
    );
    assert_eq!(
        refused,
        Err(AgentRuntimeError::FileUnavailable {
            path: missing.display().to_string()
        })
    );
    agent.silent().await;
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert!(snapshot.items.is_empty());
    assert_eq!(snapshot.turn.phase, TurnPhase::None);
    assert!(runtime.sessions().is_empty(), "nothing is listed");
}

#[tokio::test]
async fn a_routine_prompt_reaches_the_agent_whole_and_its_message_shows_the_instruction() {
    let runtime = AgentRuntime::default();
    let (_id, key, mut agent) = session(&runtime).await;
    let prompt = crate::registry::AdapterRuntimeRegistry.acp_routine_prompt(
        &crate::registry::ManualRoutineLaunchInput {
            instruction: "Review backlog".into(),
            launch_id: "launch-one".into(),
            owner_kind: "project".into(),
            owner_path: ".".into(),
            event_context: Some(r#"{"eventType":"collection.entry_created"}"#.into()),
        },
    );
    let turn = runtime
        .prompt(&key, &[PromptPart::text(prompt.clone())])
        .unwrap();
    let sent = agent.expect("session/prompt").await;
    assert_eq!(
        sent["params"]["prompt"],
        json!([{ "type": "text", "text": prompt }])
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    let message = snapshot
        .items
        .iter()
        .find(|item| item.id == format!("user:{turn}"))
        .unwrap();
    assert_eq!(message.summary, "Review backlog");
    assert_eq!(
        runtime.detail(&key, &message.id),
        DetailOutcome::Available {
            blocks: vec![DetailBlock::Text {
                text: "Review backlog".into()
            }]
        }
    );
}

#[tokio::test]
async fn a_prompt_links_a_directory_by_its_uri_ending_with_a_slash() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("notes");
    std::fs::create_dir(&folder).unwrap();
    let runtime = AgentRuntime::default();
    let (_id, key, mut agent) = session(&runtime).await;
    let turn = runtime
        .prompt(
            &key,
            &[
                PromptPart::text("Look in "),
                PromptPart::File {
                    path: folder.clone(),
                    name: "notes".into(),
                },
            ],
        )
        .unwrap();
    let prompt = agent.expect("session/prompt").await;
    let uri = format!("{}/", crate::prompt::file_uri(&folder));
    assert_eq!(
        prompt["params"]["prompt"],
        json!([
            { "type": "text", "text": "Look in " },
            { "type": "resource_link", "uri": uri, "name": "notes" },
        ])
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    let message = snapshot
        .items
        .iter()
        .find(|item| item.id == format!("user:{turn}"))
        .unwrap();
    assert_eq!(
        message.kind,
        ItemKind::UserMessage {
            segments: vec![
                MessageSegment::Text {
                    text: "Look in ".into()
                },
                MessageSegment::Link {
                    uri,
                    name: "notes".into()
                },
            ]
        }
    );
}

#[tokio::test]
async fn a_replayed_user_message_keeps_its_links_and_images_in_order() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "links", false);
    let _agent = reopened(
        &runtime,
        &launch(),
        &key,
        vec![
            user_chunk("Look at "),
            json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "resource_link", "uri": "file:///p/a.md", "name": "a.md" } }),
            json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "image", "mimeType": "image/png", "data": "iVBORw==" } }),
            user_chunk(" please"),
            agent_chunk("Done"),
            user_chunk("[@b.md](file:///p/b.md) only text"),
        ],
    )
    .await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    let users: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].summary, "Look at @a.md please");
    assert_eq!(
        users[0].kind,
        ItemKind::UserMessage {
            segments: vec![
                MessageSegment::Text {
                    text: "Look at ".into()
                },
                MessageSegment::Link {
                    uri: "file:///p/a.md".into(),
                    name: "a.md".into()
                },
                MessageSegment::Image {
                    uri: None,
                    name: None
                },
                MessageSegment::Text {
                    text: " please".into()
                },
            ]
        }
    );
    assert_eq!(
        users[1].kind,
        ItemKind::UserMessage {
            segments: Vec::new()
        },
        "links the adapter replays as text stay text for the chat to read"
    );
}

/// A host that records turn boundaries and holds each turn until released.
struct RecordingTurns {
    events: Mutex<Vec<(String, TurnBoundary)>>,
    ending_hold: Mutex<Option<crate::turns::TurnHold>>,
    release: Arc<tokio::sync::Semaphore>,
    changed: tokio::sync::Notify,
}

impl Default for RecordingTurns {
    fn default() -> Self {
        Self {
            events: Mutex::default(),
            ending_hold: Mutex::default(),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            changed: tokio::sync::Notify::new(),
        }
    }
}

impl RecordingTurns {
    fn events(&self) -> Vec<(String, Option<TurnMark>)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|(event, turn)| (event.clone(), turn.mark))
            .collect()
    }

    async fn until(&self, count: usize) {
        loop {
            let changed = self.changed.notified();
            if self.events.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::timeout(Duration::from_secs(5), changed)
                .await
                .expect("the runtime reports the turn boundary");
        }
    }
}

impl TurnObserver for RecordingTurns {
    fn began(
        &self,
        turn: &TurnBoundary,
        _work: Option<svode_core::git::version_context::VersionWork>,
    ) -> crate::turns::TurnFuture {
        self.events
            .lock()
            .unwrap()
            .push(("began".into(), turn.clone()));
        self.changed.notify_waiters();
        let release = self.release.clone();
        Box::pin(async move {
            release.acquire().await.unwrap().forget();
        })
    }

    fn ended(&self, turn: &TurnBoundary) {
        self.events
            .lock()
            .unwrap()
            .push(("ended".into(), turn.clone()));
        self.changed.notify_waiters();
    }

    fn ended_holding(&self, turn: &TurnBoundary, hold: Option<crate::turns::TurnHold>) {
        *self.ending_hold.lock().unwrap() = hold;
        self.ended(turn);
    }
}

fn observed(runtime: &AgentRuntime) -> Arc<RecordingTurns> {
    let turns = Arc::new(RecordingTurns::default());
    runtime.observe_turns(turns.clone());
    turns
}

#[tokio::test]
async fn a_turn_reports_its_boundaries_with_its_mark_and_sends_the_prompt_after_the_host() {
    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    let (_, key, mut agent) = session(&runtime).await;
    let turn = runtime
        .prompt_with(
            &key,
            &[PromptPart::text("commit this")],
            Some(TurnMark::AgentCommits),
        )
        .unwrap();
    turns.until(1).await;
    {
        let events = turns.events.lock().unwrap();
        assert_eq!(events[0].1.turn_id, turn);
        assert_eq!(events[0].1.session, key);
        assert_eq!(events[0].1.cwd, PathBuf::from("/project"));
    }
    // The prompt waits for the host to prepare for the turn.
    agent.silent().await;
    turns.release.add_permits(1);
    let prompt = agent.expect("session/prompt").await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    turns.until(2).await;
    assert_eq!(
        turns.events(),
        [
            ("began".to_string(), Some(TurnMark::AgentCommits)),
            ("ended".to_string(), Some(TurnMark::AgentCommits)),
        ]
    );

    // The next turn of the session carries no mark.
    turns.release.add_permits(1);
    runtime.prompt(&key, &[PromptPart::text("next")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    turns.until(4).await;
    assert_eq!(turns.events()[2], ("began".to_string(), None));
    assert_eq!(turns.events()[3], ("ended".to_string(), None));
}

#[tokio::test]
async fn a_live_turn_holds_host_resources_after_the_caller_leaves() {
    use svode_core::runtime::session_origin::{SessionOrigin, SessionOriginStore};

    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    let (_, key, mut agent) = session(&runtime).await;
    let config = tempfile::tempdir().unwrap();
    let origins = SessionOriginStore::new(
        config.path(),
        "0ef8a409-d71f-4536-ae01-ec65bbdae128".parse().unwrap(),
        "9a52316b-9789-4187-931c-e957e9d40435".parse().unwrap(),
    );
    let expected = SessionOrigin {
        project_id: "project".into(),
        space_id: Some("space".into()),
    };
    let origin = origins.begin(expected.clone()).unwrap();
    let hold = Arc::new(());
    let alive = Arc::downgrade(&hold);
    runtime
        .prompt_with_origin(
            &key,
            &[PromptPart::text("work")],
            None,
            Some(&origin),
            Some(hold),
            None,
        )
        .unwrap();
    turns.until(1).await;
    assert!(alive.upgrade().is_some());
    assert_eq!(
        origins.lookup(&key.origin_storage_key()).unwrap(),
        Some(expected)
    );
    turns.release.add_permits(1);
    let prompt = agent.expect("session/prompt").await;
    assert!(alive.upgrade().is_some());
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    turns.until(2).await;
    let ending = turns.ending_hold.lock().unwrap().take();
    assert!(ending.is_some());
    drop(ending);
    tokio::task::yield_now().await;
    assert!(alive.upgrade().is_none());
}

#[tokio::test]
async fn a_lost_agent_process_ends_the_turn_for_the_host() {
    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    turns.release.add_permits(1);
    let (_, key, mut agent) = session(&runtime).await;
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    agent.expect("session/prompt").await;
    assert_eq!(turns.events().len(), 1);
    drop(agent);
    turns.until(2).await;
    assert_eq!(turns.events()[1].0, "ended");
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.turn.last_outcome,
        Some(StopReason::Interrupted)
    );
}

#[tokio::test]
async fn a_cancel_while_the_host_prepares_ends_the_turn_without_the_prompt() {
    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    let (_, key, mut agent) = session(&runtime).await;
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("work")]).unwrap();
    turns.until(1).await;
    runtime.cancel(&key).unwrap();
    agent.expect("session/cancel").await;
    turns.release.add_permits(1);
    follow(&mut subscription, idle).await;
    assert_eq!(
        subscription.snapshot.turn.last_outcome,
        Some(StopReason::Cancelled)
    );
    turns.until(2).await;
    agent.silent().await;
}

#[path = "runtime_drafts_tests.rs"]
mod drafts;

/// A recorded ACP log: what the client sent and what the agent answered.
fn recorded_log(name: &str) -> Vec<(bool, Value)> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            (entry["dir"] == "out", entry["msg"].clone())
        })
        .collect()
}

/// Plays `log` as the agent: each message the client sent must come with
/// the recorded method, and each recorded answer goes back under the id of
/// the request it answers. Returns what the client sent.
async fn play(agent: &mut ScriptedAgent, log: &[(bool, Value)]) -> Vec<Value> {
    let mut received = Vec::new();
    for (sent, message) in log {
        if *sent {
            received.push(agent.expect(message["method"].as_str().unwrap()).await);
            continue;
        }
        let mut message = message.clone();
        if message.get("id").is_some() {
            message["id"] = received.last().unwrap()["id"].clone();
        }
        agent.send(message).await;
    }
    received
}

fn codex() -> AcpLaunch {
    AcpLaunch {
        agent: "codex".into(),
        ..launch()
    }
}

#[tokio::test]
async fn only_codex_is_asked_for_typed_turn_errors() {
    for (agent, declared) in [
        ("codex", true),
        ("claude-code", false),
        ("opencode", false),
        ("scripted", false),
    ] {
        let runtime = AgentRuntime::default();
        let (id, mut scripted) = attached_with(
            &runtime,
            &AcpLaunch {
                agent: agent.into(),
                ..launch()
            },
        );
        let (_, initialize) = tokio::join!(
            async {
                runtime
                    .new_session(id, Path::new("/project"), &[])
                    .await
                    .unwrap()
            },
            async {
                let initialize = scripted.expect("initialize").await;
                scripted
                    .reply(
                        &initialize,
                        json!({ "protocolVersion": 1, "agentCapabilities": {} }),
                    )
                    .await;
                let new_session = scripted.expect("session/new").await;
                scripted
                    .reply(&new_session, json!({ "sessionId": "s1" }))
                    .await;
                initialize
            }
        );
        let capabilities = &initialize["params"]["clientCapabilities"];
        let expected = declared.then(
            || json!({ "jetbrains": { "air": { "version": 1, "capabilities": ["sessionFailure"] } } }),
        );
        assert_eq!(capabilities.get("_meta"), expected.as_ref(), "{agent}");
        assert_eq!(
            capabilities["elicitation"],
            json!({ "form": {} }),
            "{agent}"
        );
    }
}

/// DF-226: codex-acp 2.1.1 with a mock provider answering 400, recorded
/// with the `sessionFailure` capability declared.
#[tokio::test]
async fn a_codex_turn_the_provider_refuses_ends_error_with_its_one_error_item() {
    let log = recorded_log("df226/codex-session-failure.jsonl");
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &codex());
    let (key, received) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        play(&mut agent, &log[..5])
    );
    assert_eq!(
        received[0]["params"]["clientCapabilities"], log[0].1["params"]["clientCapabilities"],
        "Svode declares what the recording declared"
    );

    let mut subscription = runtime.subscribe(&key).unwrap();
    let turn = runtime.prompt(&key, &[PromptPart::text("say hi")]).unwrap();
    play(&mut agent, &log[5..]).await;
    follow(&mut subscription, idle).await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        snapshot.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::Error)
        })
    );
    let items: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.turn_id.as_deref() == Some(turn.as_str()))
        .collect();
    let errors: Vec<_> = items
        .iter()
        .filter(|item| item.kind == ItemKind::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{items:?}");
    assert_eq!(
        errors[0].summary,
        r#"{"error": {"message": "The 'x' model is not supported", "type": "invalid_request_error", "code": "model_not_supported"}}"#
    );
    assert!(
        !items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::AgentMessage { .. })),
        "the warning before the error is no agent text: {items:?}"
    );
    let warnings: Vec<_> = items
        .iter()
        .filter(|item| item.kind == ItemKind::Warning)
        .collect();
    assert_eq!(warnings.len(), 1, "{items:?}");
    assert!(
        warnings[0]
            .summary
            .starts_with("Model metadata for `mock-model` not found"),
        "{}",
        warnings[0].summary
    );
    assert!(items.iter().any(|item| matches!(
        item.kind,
        ItemKind::TurnOutcome {
            reason: StopReason::Error,
            ..
        }
    )));
    assert_eq!(
        runtime.connection_status(id).unwrap().state,
        ConnectionState::Ready,
        "a typed turn error is no protocol fault"
    );
}

#[tokio::test]
async fn a_typed_warning_or_retry_leaves_the_turn_to_its_stop_reason() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &codex());
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    let warning = json!({ "jetbrains": { "air": { "version": 1, "sessionFailure": {
        "id": "s1:notice:1", "revision": 1, "category": "service", "severity": "warning",
        "title": "Reconnecting... 1/5", "actions": [], "willRetry": true
    } } } });

    let mut subscription = runtime.subscribe(&key).unwrap();
    let turn = runtime.prompt(&key, &[PromptPart::text("say hi")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .update(
            "s1",
            json!({ "sessionUpdate": "session_info_update", "_meta": warning }),
        )
        .await;
    agent
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "hi" } }))
        .await;
    agent
        .reply(
            &prompt,
            json!({ "stopReason": "end_turn", "_meta": warning }),
        )
        .await;
    follow(&mut subscription, idle).await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        snapshot.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::EndTurn)
        })
    );
    let items: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.turn_id.as_deref() == Some(turn.as_str()))
        .collect();
    assert!(!items.iter().any(|item| item.kind == ItemKind::Error));
    assert!(
        items
            .iter()
            .any(|item| item.kind == ItemKind::Warning && item.summary == "Reconnecting... 1/5"),
        "a warning shows without failing the turn: {items:?}"
    );
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::AgentMessage { .. }) && item.summary == "hi")
    );

    // An answer without the extension ends the turn by its stop reason.
    let next = runtime.prompt(&key, &[PromptPart::text("again")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .reply(
            &prompt,
            json!({ "stopReason": "end_turn", "_meta": { "quota": {} } }),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(next.as_str())
    })
    .await;
    assert_eq!(
        subscription.snapshot.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::EndTurn)
        })
    );
}

#[tokio::test]
async fn the_title_of_a_typed_turn_error_is_bounded_like_agent_text() {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &codex());
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    let title = "ошибка ".repeat(2_000);
    let mut subscription = runtime.subscribe(&key).unwrap();
    runtime.prompt(&key, &[PromptPart::text("say hi")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent
        .reply(
            &prompt,
            json!({ "stopReason": "end_turn", "_meta": { "jetbrains": { "air": { "version": 1,
                "sessionFailure": { "severity": "error", "title": title, "actions": ["retry"] } } } } }),
        )
        .await;
    follow(&mut subscription, idle).await;

    let error = subscription
        .snapshot
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Error)
        .unwrap();
    assert!(error.summary.len() <= 4 * 1024);
    assert!(title.starts_with(&error.summary));
    assert!(error.has_detail);
}

/// Opens a Codex session and starts a turn; returns the runtime, the
/// session, the agent, the subscription, the turn and its prompt request.
async fn codex_turn() -> (
    AgentRuntime,
    SessionKey,
    ScriptedAgent,
    SessionSubscription,
    String,
    Value,
) {
    let runtime = AgentRuntime::default();
    let (id, mut agent) = attached_with(&runtime, &codex());
    let (key, ()) = tokio::join!(
        async {
            runtime
                .new_session(id, Path::new("/project"), &[])
                .await
                .unwrap()
        },
        agent.open_session()
    );
    let subscription = runtime.subscribe(&key).unwrap();
    let turn = runtime.prompt(&key, &[PromptPart::text("say hi")]).unwrap();
    let prompt = agent.expect("session/prompt").await;
    (runtime, key, agent, subscription, turn, prompt)
}

fn air(failure: Value) -> Value {
    json!({ "jetbrains": { "air": { "version": 1, "sessionFailure": failure } } })
}

fn failure_update(failure: Value) -> Value {
    json!({ "sessionUpdate": "session_info_update", "_meta": air(failure) })
}

fn failure_items(snapshot: &SessionSnapshot) -> Vec<(ItemKind, String)> {
    snapshot
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Warning | ItemKind::Error))
        .map(|item| (item.kind.clone(), item.summary.clone()))
        .collect()
}

/// DF-226 R2a: retries of one failure update one warning in place, and the
/// terminal error of that failure takes its place.
#[tokio::test]
async fn retries_of_a_failure_update_one_warning_its_terminal_error_replaces() {
    let (runtime, key, mut agent, mut subscription, turn, prompt) = codex_turn().await;
    let retry = |revision: u64, attempt: u64| {
        failure_update(json!({
            "id": "t1:error", "revision": revision, "category": "service",
            "severity": "warning", "title": format!("Reconnecting... {attempt}/5"), "actions": []
        }))
    };
    agent.update("s1", retry(1, 1)).await;
    agent.update("s1", retry(2, 2)).await;
    agent.update("s1", retry(1, 1)).await;
    agent.update("s1", retry(2, 3)).await;
    agent
        .update(
            "s1",
            failure_update(json!({
                "id": "s1:notice:1", "revision": 1, "severity": "warning", "title": "after"
            })),
        )
        .await;
    follow(&mut subscription, |snapshot| {
        snapshot.items.iter().any(|item| item.summary == "after")
    })
    .await;
    assert_eq!(
        failure_items(&subscription.snapshot),
        vec![
            (ItemKind::Warning, "Reconnecting... 2/5".into()),
            (ItemKind::Warning, "after".into()),
        ],
        "a stale or equal revision leaves the warning as it is"
    );
    let warning = subscription
        .snapshot
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Warning)
        .unwrap()
        .clone();
    assert_eq!(warning.turn_id.as_deref(), Some(turn.as_str()));
    assert_eq!(
        subscription.snapshot.turn.phase,
        TurnPhase::Running,
        "a warning does not end the turn"
    );

    agent
        .reply(
            &prompt,
            json!({ "stopReason": "end_turn", "_meta": air(json!({
                "id": "t1:error", "revision": 3, "category": "service",
                "severity": "error", "title": "stream disconnected", "actions": ["retry"]
            })) }),
        )
        .await;
    follow(&mut subscription, idle).await;
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        failure_items(&snapshot),
        vec![
            (ItemKind::Error, "stream disconnected".into()),
            (ItemKind::Warning, "after".into()),
        ],
        "one error item of the turn instead of the warning"
    );
    let position = |id: &str| snapshot.items.iter().position(|item| item.id == id);
    assert_eq!(
        position(&warning.id),
        snapshot
            .items
            .iter()
            .position(|item| item.kind == ItemKind::Error),
        "the error takes the place of the warning"
    );
    assert_eq!(
        snapshot.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::Error)
        })
    );
}

/// DF-226 R2a: a typed error of a session info update is an error item
/// that leaves the turn to its prompt answer; details follow the title;
/// a failure without an id, a title or a known severity shows nothing; the
/// title of the update still renames the session.
#[tokio::test]
async fn a_typed_error_of_an_update_leaves_the_turn_and_odd_failures_show_nothing() {
    let (runtime, key, mut agent, mut subscription, _turn, prompt) = codex_turn().await;
    agent
        .update(
            "s1",
            failure_update(json!({
                "id": "other:error", "revision": 1, "severity": "error", "title": "earlier turn failed"
            })),
        )
        .await;
    agent
        .update(
            "s1",
            failure_update(json!({
                "id": "s1:notice:1", "revision": 1, "severity": "warning",
                "title": "Config warning", "details": "line 3: unknown key"
            })),
        )
        .await;
    for dropped in [
        json!({ "id": "s1:notice:2", "revision": 1, "severity": "info", "title": "note" }),
        json!({ "id": "s1:notice:3", "revision": 1, "severity": "warning", "title": "" }),
        json!({ "revision": 1, "severity": "warning", "title": "no id" }),
    ] {
        agent.update("s1", failure_update(dropped)).await;
    }
    let mut renamed = failure_update(json!({ "severity": "warning", "title": "no id" }));
    renamed["title"] = json!("Renamed");
    agent.update("s1", renamed).await;
    agent
        .reply(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    follow(&mut subscription, idle).await;

    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(
        failure_items(&snapshot),
        vec![
            (ItemKind::Error, "earlier turn failed".into()),
            (
                ItemKind::Warning,
                "Config warning\n\nline 3: unknown key".into()
            ),
        ]
    );
    assert_eq!(
        snapshot.turn.status,
        SessionStatus::runtime(SessionState::Idle {
            stop_reason: Some(StopReason::EndTurn)
        }),
        "only the prompt answer ends the turn"
    );
    assert_eq!(snapshot.title.as_deref(), Some("Renamed"));
}

/// R9 of DF-367: an agent process and an adapter diagnostic Svode starts get
/// no `SVODE_SECRET_*` of the host, inherited or from a captured login
/// environment, while the variables of the agent's description stay.
#[cfg(unix)]
#[tokio::test]
async fn launched_agents_do_not_inherit_secret_overrides() {
    const CHILD: &str = "SVODE_AGENTS_SECRET_ENV_CHILD";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = PathBuf::from(dir);
        let runtime = AgentRuntime::new(RuntimeConfig::default());
        for (name, environment) in [
            ("inherited", None),
            (
                "captured",
                Some(crate::runtime::LaunchEnvironment::new([
                    ("PATH".into(), std::env::var_os("PATH").unwrap()),
                    ("SVODE_SECRET_CAPTURED".into(), "captured".into()),
                    ("SVODE_VISIBLE".into(), "visible".into()),
                ])),
            ),
        ] {
            let output = dir.join(name);
            let launch = AcpLaunch {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".into(), format!("env > '{}'", output.display())],
                environment,
                env: BTreeMap::from([("SVODE_DECLARED".into(), "declared".into())]),
                cwd: dir.clone(),
                ..launch()
            };
            // The script exits before `initialize`; its environment is written.
            assert!(runtime.connect(launch).await.is_err());
            let seen = std::fs::read_to_string(&output).unwrap();
            assert!(!seen.contains("SVODE_SECRET_"), "{name}: {seen}");
            assert!(seen.contains("SVODE_VISIBLE=visible"), "{name}: {seen}");
            assert!(seen.contains("SVODE_DECLARED=declared"), "{name}: {seen}");
        }
        let diagnostic = crate::registry::RuntimeCommandRunner::run(
            &crate::registry::SystemRuntimeCommandRunner,
            &crate::registry::RuntimeCommandRequest {
                program: PathBuf::from("/bin/sh"),
                arguments: vec!["-c".into(), "env".into()],
                cwd: dir.clone(),
                search_path: None,
            },
        )
        .await
        .unwrap();
        assert!(
            !diagnostic.stdout.contains("SVODE_SECRET_"),
            "{}",
            diagnostic.stdout
        );
        assert!(diagnostic.stdout.contains("SVODE_VISIBLE=visible"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::tests::launched_agents_do_not_inherit_secret_overrides",
            "--nocapture",
        ])
        .env(CHILD, dir.path())
        .env("SVODE_SECRET_LEAK", "leak")
        .env("SVODE_VISIBLE", "visible")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed;"), "{stdout}");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn prepared_connection_requires_binding_before_agent_exec_and_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("agent-pids");
    let launch = AcpLaunch {
        lists_catalog: true,
        ..tree_agent_then(&pids, "while IFS= read -r line; do :; done")
    };
    let runtime = AgentRuntime::default();

    let denied_plan = ExecutionScopePlan::new();
    let denied_id = denied_plan.id();
    let denied = runtime
        .connect_prepared(launch.clone(), denied_plan, |observation| {
            assert_eq!(observation.observation().id, denied_id);
            assert!(!pids.exists());
            std::future::ready(Err(AgentRuntimeError::Spawn {
                message: "binding refused".into(),
            }))
        })
        .await;
    assert_eq!(
        denied.unwrap_err(),
        AgentRuntimeError::Spawn {
            message: "binding refused".into()
        }
    );
    assert!(!pids.exists());

    let committed_plan = ExecutionScopePlan::new();
    let committed_id = committed_plan.id();
    let committed = runtime
        .connect_prepared(launch.clone(), committed_plan, |observation| {
            assert_eq!(observation.observation().id, committed_id);
            assert!(!pids.exists());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    let original = tree_pids(&pids).await;
    let witness = committed.execution_scope().unwrap();
    assert_eq!(witness.observation().id, committed_id);

    let ordinary_agent = launch.agent.clone();
    let ordinary = runtime.acquire(launch).await.unwrap();
    assert_ne!(ordinary.connection(), committed.connection());
    assert!(ordinary.execution_scope().is_none());
    assert_eq!(
        runtime.catalog_connections(),
        vec![CatalogConnection {
            connection: ordinary.connection(),
            agent: ordinary_agent
        }],
    );
    let independent = tree_pids(&pids).await;
    assert_ne!(independent, original);
    runtime
        .close_connection(committed.connection())
        .await
        .unwrap();
    assert_tree_ended(original).await;
    assert!(ordinary.is_open());
    assert!(
        witness.confirmed_cessation().is_some(),
        "reaped root and empty controlled group prove live-owner cessation"
    );
    runtime
        .close_connection(ordinary.connection())
        .await
        .unwrap();
    assert_tree_ended(independent).await;
}

/// Real stdio ACP peer behind the existing macOS prepared execution gate.
/// The peer records each prompt it actually receives; all requests and
/// replies stay in the fixture, with no provider or external service.
#[cfg(target_os = "macos")]
async fn scoped_fixture(
    runtime: &AgentRuntime,
    dir: &Path,
    session_id: &str,
) -> (ConnectionLease, SessionKey, PathBuf) {
    let trace = dir.join(format!("{session_id}.prompts"));
    let mut launch = sh_agent(&[
        ("SVODE_SCOPE_SESSION", session_id),
        ("SVODE_SCOPE_TRACE", trace.to_str().unwrap()),
    ]);
    launch.cwd = dir.to_owned();
    launch.args[1] = r#"pending=''
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$SVODE_SCOPE_SESSION";;
    *'"method":"session/prompt"'*)
      printf 'prompt\n' >> "$SVODE_SCOPE_TRACE"
      case "$line" in
        *'"text":"hold"'*) pending="$id";;
        *'"text":"loss"'*) exit 0;;
        *'"text":"max-tokens"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"max_tokens"}}\n' "$id";;
        *'"text":"max-turns"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"max_turn_requests"}}\n' "$id";;
        *'"text":"refusal"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"refusal"}}\n' "$id";;
        *'"text":"typed-error"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"jetbrains":{"air":{"sessionFailure":{"severity":"error","title":"typed failure"}}}}}}\n' "$id";;
        *'"text":"remote-error"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture error"}}\n' "$id";;
        *'"text":"unknown-outcome"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"unknown"}}\n' "$id";;
        *'"text":"malformed-outcome"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
        *'"text":"malformed-error"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{}}\n' "$id";;
        *'"text":"missing-envelope"'*) printf '{"id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
        *'"text":"ambiguous-envelope"'*) printf '{"jsonrpc":"2.0","id":%s,"result":null,"error":{"code":-32603,"message":"ambiguous"}}\n' "$id";;
        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
      esac;;
    *'"method":"session/cancel"'*)
      if [ -n "$pending" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$pending"
        pending=''
      fi;;
  esac
done"#.into();
    let claim = runtime
        .writers()
        .claim_launch(session_id, Writer::Acp)
        .unwrap();
    let plan = ExecutionScopePlan::new();
    let id = plan.id();
    let lease = runtime
        .connect_prepared(launch, plan, |witness| {
            assert_eq!(witness.observation().id, id);
            assert!(witness.awaiting_activation());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    let key = runtime
        .new_launch_session(lease.connection(), dir, &LaunchValues::default(), claim)
        .await
        .unwrap();
    assert_eq!(key.session_id, session_id);
    (lease, key, trace)
}

#[cfg(target_os = "macos")]
async fn scoped_terminal(prompt: ScopedPrompt) -> Option<ScopedTerminalReceipt> {
    tokio::time::timeout(Duration::from_secs(5), prompt.terminal())
        .await
        .expect("scoped prompt task finishes")
}

#[cfg(target_os = "macos")]
fn received_prompts(trace: &Path) -> usize {
    std::fs::read_to_string(trace).map_or(0, |text| text.lines().count())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_prompt_receipts_require_actual_definitive_current_turn_and_exact_lease() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let (lease, key, trace) = scoped_fixture(&runtime, dir.path(), "first").await;
    let (other, other_key, other_trace) = scoped_fixture(&runtime, dir.path(), "other").await;
    let scope_id = lease.execution_scope().unwrap().observation().id;
    let ordinary = runtime.acquire(sh_agent(&[])).await.unwrap();
    assert!(ordinary.execution_scope().is_none());
    let ordinary_key = runtime
        .new_session(ordinary.connection(), dir.path(), &[])
        .await
        .unwrap();
    assert!(
        runtime
            .prompt_scoped(
                &ordinary,
                &ordinary_key,
                &[PromptPart::text("unbound")],
                None,
                None
            )
            .is_err()
    );
    assert!(
        runtime
            .subscribe(&ordinary_key)
            .unwrap()
            .snapshot
            .turn
            .turn_id
            .is_none()
    );
    runtime
        .close_connection(ordinary.connection())
        .await
        .unwrap();
    let observer = observed(&runtime);
    assert!(
        runtime
            .prompt_scoped(&other, &key, &[PromptPart::text("wrong")], None, None)
            .is_err()
    );
    assert!(
        runtime
            .prompt_scoped(&lease, &other_key, &[PromptPart::text("wrong")], None, None)
            .is_err()
    );
    assert_eq!(
        (received_prompts(&trace), received_prompts(&other_trace)),
        (0, 0)
    );

    let cases = [
        ("end", StopReason::EndTurn, true),
        ("max-tokens", StopReason::MaxTokens, true),
        ("max-turns", StopReason::MaxTurnRequests, true),
        ("refusal", StopReason::Refusal, true),
        ("typed-error", StopReason::Error, true),
        ("remote-error", StopReason::Error, true),
        ("unknown-outcome", StopReason::Error, false),
        ("malformed-outcome", StopReason::Error, false),
        ("malformed-error", StopReason::Error, false),
        ("missing-envelope", StopReason::EndTurn, false),
        ("ambiguous-envelope", StopReason::Error, false),
    ];
    for (index, (text, outcome, definitive)) in cases.into_iter().enumerate() {
        observer.release.add_permits(1);
        let accepted = runtime
            .prompt_scoped(&lease, &key, &[PromptPart::text(text)], None, None)
            .unwrap();
        let turn = accepted.turn_id().to_owned();
        let receipt = scoped_terminal(accepted).await;
        assert_eq!(receipt.is_some(), definitive, "{text}");
        if let Some(receipt) = receipt {
            assert_eq!(receipt.outcome(), outcome);
            assert_eq!(receipt.origin(), ScopedTerminalOrigin::ProtocolResponse);
            assert_eq!(receipt.scope().observation().id, scope_id);
            assert!(receipt.scope().confirmed_cessation().is_none());
            assert_eq!(receipt.session(), &key);
            assert_eq!(receipt.turn_id(), turn);
            assert!(receipt.is_for(&runtime, &lease, &key, &turn));
            assert!(!receipt.is_for(&runtime, &other, &key, &turn));
            assert!(!receipt.is_for(&runtime, &lease, &other_key, &turn));
            assert!(!receipt.is_for(&runtime, &lease, &key, "different-turn"));
            assert!(!receipt.is_for(&AgentRuntime::default(), &lease, &key, &turn));
        }
        let subscription = runtime.subscribe(&key).unwrap();
        assert_eq!(
            subscription.snapshot.turn.last_outcome,
            Some(outcome),
            "{text}"
        );
        assert_eq!(
            subscription.snapshot.turn.turn_id.as_deref(),
            Some(turn.as_str())
        );
        assert_eq!(observer.events().len(), (index + 1) * 2);
        assert_eq!(
            received_prompts(&trace),
            index + 1,
            "one accepted prompt is one dispatch"
        );
    }

    // No scoped receipt for ordinary prompts or historical projection:
    // the normal API still uses its own same task with no receipt handle.
    observer.release.add_permits(1);
    let mut subscription = runtime.subscribe(&key).unwrap();
    let turn = runtime
        .prompt(&key, &[PromptPart::text("ordinary")])
        .unwrap();
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
    })
    .await;
    observer.until(24).await;
    assert_eq!(received_prompts(&trace), 12);
    assert_eq!(received_prompts(&other_trace), 0);
    runtime.close_connection(lease.connection()).await.unwrap();
    runtime.close_connection(other.connection()).await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_prompt_producer_observes_only_the_actual_fresh_turn() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let (lease, key, trace) = scoped_fixture(&runtime, dir.path(), "producer").await;
    let (other, other_key, other_trace) = scoped_fixture(&runtime, dir.path(), "foreign").await;
    let observer = observed(&runtime);
    let scope_id = lease.execution_scope().unwrap().observation().id;

    assert!(
        runtime
            .prompt_scoped_observed(
                &other,
                &key,
                &[PromptPart::text("wrong")],
                None,
                None,
                |_| panic!("wrong lease cannot observe a producer")
            )
            .is_err()
    );
    assert!(
        runtime
            .prompt_scoped_observed(
                &lease,
                &other_key,
                &[PromptPart::text("wrong")],
                None,
                None,
                |_| panic!("wrong session cannot observe a producer")
            )
            .is_err()
    );
    let mut refused = None;
    assert!(
        runtime
            .prompt_scoped_observed(
                &lease,
                &key,
                &[PromptPart::text("refused")],
                None,
                None,
                |turn| {
                    refused = Some(turn);
                    Err(AgentRuntimeError::WriterRequired)
                }
            )
            .is_err()
    );
    let refused = refused.unwrap();
    assert!(!runtime.is_current_session_turn(&refused));
    assert!(observer.events().is_empty());
    assert_eq!(received_prompts(&trace), 0);
    assert!(
        runtime
            .subscribe(&key)
            .unwrap()
            .snapshot
            .turn
            .turn_id
            .is_none()
    );

    let mut witness = None;
    let prompt = runtime
        .prompt_scoped_observed(
            &lease,
            &key,
            &[PromptPart::text("end")],
            None,
            None,
            |turn| {
                // The actual callback precedes even the task's observer, so
                // no second prompt/session path can have already dispatched.
                assert!(observer.events().is_empty());
                witness = Some(turn);
                Ok(())
            },
        )
        .unwrap();
    let witness = witness.unwrap();
    assert_eq!(witness.session(), &key);
    assert_eq!(witness.turn_id(), prompt.turn_id());
    assert_eq!(
        witness.execution_scope().map(|scope| scope.id),
        Some(scope_id)
    );
    observer.until(1).await;
    assert_eq!(received_prompts(&trace), 0);
    assert!(runtime.is_current_session_turn(&witness));
    assert!(!runtime.is_current_session_turn(&refused));
    assert!(!AgentRuntime::default().is_current_session_turn(&witness));
    observer.release.add_permits(1);
    let receipt = scoped_terminal(prompt).await.unwrap();
    assert!(receipt.is_for(&runtime, &lease, &key, witness.turn_id()));
    assert_eq!(receipt.outcome(), StopReason::EndTurn);
    assert_eq!(receipt.origin(), ScopedTerminalOrigin::ProtocolResponse);
    assert_eq!(receipt.scope().observation().id, scope_id);
    assert!(!runtime.is_current_session_turn(&witness));
    assert_eq!(received_prompts(&trace), 1);

    let mut second = None;
    let prompt = runtime
        .prompt_scoped_observed(
            &lease,
            &key,
            &[PromptPart::text("end")],
            None,
            None,
            |turn| {
                second = Some(turn);
                Ok(())
            },
        )
        .unwrap();
    let second = second.unwrap();
    observer.until(3).await;
    assert!(runtime.is_current_session_turn(&second));
    assert!(!runtime.is_current_session_turn(&witness));
    runtime.cancel(&key).unwrap();
    observer.release.add_permits(1);
    let receipt = scoped_terminal(prompt).await.unwrap();
    assert_eq!(
        receipt.origin(),
        ScopedTerminalOrigin::CancelledBeforePrompt
    );
    assert!(!runtime.is_current_session_turn(&second));
    assert_eq!(received_prompts(&trace), 1);
    assert_eq!(received_prompts(&other_trace), 0);
    runtime.close_connection(lease.connection()).await.unwrap();
    runtime.close_connection(other.connection()).await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_prompt_cancel_and_connection_loss_do_not_confuse_outcome_or_fence() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let (lease, key, trace) = scoped_fixture(&runtime, dir.path(), "cancel").await;
    let observer = observed(&runtime);
    let hold = Arc::new(());
    let accepted = runtime
        .prompt_scoped(
            &lease,
            &key,
            &[PromptPart::text("never-sent")],
            None,
            Some(hold.clone()),
        )
        .unwrap();
    let before_send = accepted.turn_id().to_owned();
    observer.until(1).await;
    runtime.cancel(&key).unwrap();
    observer.release.add_permits(1);
    let receipt = scoped_terminal(accepted).await.unwrap();
    assert_eq!(receipt.outcome(), StopReason::Cancelled);
    assert_eq!(receipt.turn_id(), before_send);
    assert_eq!(
        receipt.origin(),
        ScopedTerminalOrigin::CancelledBeforePrompt
    );
    assert_eq!(
        Arc::strong_count(&hold),
        2,
        "existing observer retains the hold"
    );
    assert_eq!(received_prompts(&trace), 0);

    // Actual prompt is in flight, and only the peer's correlated
    // definitive cancelled response confirms it.
    observer.release.add_permits(1);
    let accepted = runtime
        .prompt_scoped(&lease, &key, &[PromptPart::text("hold")], None, None)
        .unwrap();
    let in_flight = accepted.turn_id().to_owned();
    tokio::time::timeout(Duration::from_secs(5), async {
        while received_prompts(&trace) != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    runtime.cancel(&key).unwrap();
    let receipt2 = scoped_terminal(accepted).await.unwrap();
    assert_eq!(receipt2.outcome(), StopReason::Cancelled);
    assert_eq!(receipt2.origin(), ScopedTerminalOrigin::ProtocolResponse);
    assert!(receipt2.is_for(&runtime, &lease, &key, &in_flight));
    assert!(!receipt.is_for(&runtime, &lease, &key, &in_flight));
    assert!(receipt2.scope().confirmed_cessation().is_none());

    // Abandoning the delivery is not another execution or lost projection.
    let abandoned = runtime
        .prompt_scoped(&lease, &key, &[PromptPart::text("abandoned")], None, None)
        .unwrap();
    let abandoned_turn = abandoned.turn_id().to_owned();
    drop(abandoned);
    let mut subscription = runtime.subscribe(&key).unwrap();
    observer.release.add_permits(1);
    follow(&mut subscription, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(abandoned_turn.as_str())
    })
    .await;
    observer.until(6).await;
    assert_eq!(received_prompts(&trace), 2);

    let accepted = runtime
        .prompt_scoped(&lease, &key, &[PromptPart::text("loss")], None, None)
        .unwrap();
    observer.release.add_permits(1);
    assert!(scoped_terminal(accepted).await.is_none());
    assert_eq!(received_prompts(&trace), 3);
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.turn.last_outcome,
        Some(StopReason::Interrupted)
    );

    // An accepted turn retired before the provider prompt is sent cannot
    // later confirm an ordinary result, even if a session key is retained.
    let first_dir = dir.path().join("retired-first");
    let second_dir = dir.path().join("retired-second");
    std::fs::create_dir(&first_dir).unwrap();
    std::fs::create_dir(&second_dir).unwrap();
    let (retired, key, trace) = scoped_fixture(&runtime, &first_dir, "retired").await;
    let accepted = runtime
        .prompt_scoped(&retired, &key, &[PromptPart::text("retired")], None, None)
        .unwrap();
    observer.until(9).await;
    runtime
        .close_connection(retired.connection())
        .await
        .unwrap();
    let (replacement, new_key, new_trace) = scoped_fixture(&runtime, &second_dir, "retired").await;
    assert_eq!(new_key, key);
    let next = runtime
        .prompt_scoped(
            &replacement,
            &new_key,
            &[PromptPart::text("replacement")],
            None,
            None,
        )
        .unwrap();
    let next_turn = next.turn_id().to_owned();
    observer.until(10).await;
    observer.release.add_permits(2);
    assert!(scoped_terminal(accepted).await.is_none());
    let new_receipt = scoped_terminal(next).await.unwrap();
    assert!(new_receipt.is_for(&runtime, &replacement, &key, &next_turn));
    assert!(!new_receipt.is_for(&runtime, &retired, &key, &next_turn));
    assert_eq!(new_receipt.outcome(), StopReason::EndTurn);
    assert_eq!(received_prompts(&trace), 0);
    assert_eq!(received_prompts(&new_trace), 1);
    assert_eq!(observer.events().len(), 12);
    runtime
        .close_connection(replacement.connection())
        .await
        .unwrap();
}

#[tokio::test]
async fn canonical_managed_turn_is_only_the_fresh_prompt_and_never_replays() {
    use std::sync::Mutex;

    struct Custody(Mutex<Option<(SessionKey, String)>>);
    impl crate::prompt::PromptAdmission for Custody {
        fn claim(&self, key: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
            *self.0.lock().unwrap() = Some((key.clone(), turn.to_owned()));
            Ok(())
        }
    }

    let runtime = AgentRuntime::default();
    let (id, key, mut agent) = session(&runtime).await;
    // A freshly created draft, even with its writer, is not a continuation.
    assert!(runtime.observe_canonical_session_writer(&key).is_none());
    confirm_session_writer(&runtime, id, &key, &mut agent).await;
    let writer = runtime.observe_canonical_session_writer(&key).unwrap();
    let foreign = AgentRuntime::default();
    let (foreign_id, foreign_key, mut foreign_agent) = session(&foreign).await;
    assert_eq!(foreign_key, key);
    confirm_session_writer(&foreign, foreign_id, &foreign_key, &mut foreign_agent).await;
    assert!(
        foreign
            .prompt_canonical_observed(
                &writer,
                &[PromptPart::text("foreign")],
                None,
                None,
                None,
                || true,
                |_| panic!("foreign producer accepted"),
            )
            .is_err()
    );

    foreign_agent.silent().await;
    let custody = Custody(Mutex::new(None));
    let mut accepted = None;
    let mut updates = runtime.watch(&key).unwrap();
    let turn = runtime
        .prompt_canonical_observed(
            &writer,
            &[PromptPart::text("managed")],
            None,
            None,
            Some(&custody),
            || true,
            |witness| {
                // The ordinary custody claim precedes the producer callback.
                assert_eq!(
                    custody.0.lock().unwrap().as_ref().unwrap(),
                    &(key.clone(), witness.turn_id().to_owned())
                );
                accepted = Some(witness);
            },
        )
        .unwrap();
    let first = accepted.unwrap();
    assert_eq!(first.turn_id(), &turn);
    assert_eq!(first.session(), &key);
    assert!(runtime.is_current_session_turn(&first));
    assert!(!foreign.is_current_session_turn(&first));
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(prompt["params"]["prompt"][0]["text"], "managed");
    assert_eq!(
        runtime.prompt_canonical_observed(
            &writer,
            &[PromptPart::text("duplicate")],
            None,
            None,
            None,
            || true,
            |_| panic!("second active turn accepted"),
        ),
        Err(AgentRuntimeError::TurnActive)
    );
    agent.silent().await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    follow(&mut updates, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(turn.as_str())
    })
    .await;
    assert!(!runtime.is_current_session_turn(&first));
    assert!(runtime.is_current_session_writer(&writer, id, &key));

    // A later ordinary/neutral prompt has no way to revive the managed
    // observation, even with the same still-current session and writer.
    let later = runtime
        .prompt(&key, &[PromptPart::text("ordinary")])
        .unwrap();
    let request = agent.expect("session/prompt").await;
    assert!(!runtime.is_current_session_turn(&first));
    agent
        .reply(&request, json!({"stopReason":"end_turn"}))
        .await;
    follow(&mut updates, |snapshot| {
        idle(snapshot) && snapshot.turn.turn_id.as_deref() == Some(later.as_str())
    })
    .await;

    let mut accepted = None;
    runtime
        .prompt_canonical_observed(
            &writer,
            &[PromptPart::text("interrupt")],
            None,
            None,
            None,
            || true,
            |witness| accepted = Some(witness),
        )
        .unwrap();
    let interrupted = accepted.unwrap();
    let _ = agent.expect("session/prompt").await;
    assert!(runtime.is_current_session_turn(&interrupted));
    assert!(!runtime.is_current_session_turn(&first));
    drop(agent);
    follow(&mut updates, |snapshot| {
        snapshot.writer == WriterState::None
    })
    .await;
    assert!(!runtime.is_current_session_turn(&interrupted));
    assert!(runtime.observe_canonical_session_writer(&key).is_none());

    // The identical session key reattached on a new connection cannot
    // acquire a fresh turn from the retired writer evidence.
    let (new_id, mut new_agent) = attached_with(&runtime, &reading(None));
    let (opened, ()) = tokio::join!(
        runtime.open_session(
            new_id,
            &key,
            Path::new("/project"),
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[]
        ),
        async {
            new_agent.initialize(json!({"loadSession":true})).await;
            let load = new_agent.expect("session/load").await;
            new_agent.reply(&load, json!({})).await;
        },
    );
    opened.unwrap();
    assert!(runtime.observe_canonical_session_writer(&key).is_some());
    assert_eq!(
        runtime.prompt_canonical_observed(
            &writer,
            &[PromptPart::text("stale")],
            None,
            None,
            None,
            || true,
            |_| panic!("retired writer accepted"),
        ),
        Err(AgentRuntimeError::WriterRequired)
    );
    assert!(!runtime.is_current_session_turn(&first));
    assert!(!runtime.is_current_session_turn(&interrupted));
    new_agent.silent().await;
    runtime.shutdown().await;
    foreign.shutdown().await;
}

#[tokio::test]
async fn canonical_managed_turn_refused_custody_has_no_callback_or_provider_prompt() {
    struct Refuse;
    impl crate::prompt::PromptAdmission for Refuse {
        fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
            Err(AgentRuntimeError::SessionOrigin {
                message: "refused".into(),
            })
        }
    }
    let runtime = AgentRuntime::default();
    let (id, key, mut agent) = session(&runtime).await;
    confirm_session_writer(&runtime, id, &key, &mut agent).await;
    let writer = runtime.observe_canonical_session_writer(&key).unwrap();
    let before = runtime.watch(&key).unwrap().snapshot.turn.turn_id;
    assert!(matches!(
        runtime.prompt_canonical_observed(
            &writer,
            &[PromptPart::text("refused")],
            None,
            None,
            Some(&Refuse),
            || true,
            |_| panic!("custody-refused producer accepted"),
        ),
        Err(AgentRuntimeError::SessionOrigin { .. })
    ));
    let after = runtime.watch(&key).unwrap().snapshot.turn;
    assert_eq!(after.turn_id, before);
    assert_eq!(after.phase, TurnPhase::None);
    agent.silent().await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native_connection_root {
    use super::*;

    // Actual stdio ACP over the existing spawned connection, not a
    // ProcessTree attached to the scripted in-memory transport. Two
    // sessions on the same launch can both have an outstanding prompt.
    fn peer(dir: &Path) -> AcpLaunch {
        let dir = dir.canonicalize().unwrap();
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native_connection_root.c");
        let agent = dir.join("peer");
        let replacement = dir.join("replacement");
        #[cfg(target_os = "macos")]
        let compiler = "/usr/bin/clang";
        #[cfg(target_os = "linux")]
        let compiler = "/usr/bin/cc";
        for (executable, define) in [(&agent, None), (&replacement, Some("-DROOT_REPLACEMENT"))] {
            assert!(
                std::process::Command::new(compiler)
                    .arg("-O2")
                    .args(define)
                    .arg(&source)
                    .arg("-o")
                    .arg(executable)
                    .status()
                    .unwrap()
                    .success()
            );
            #[cfg(target_os = "macos")]
            assert!(
                std::process::Command::new("/usr/bin/codesign")
                    .args([
                        "--force",
                        "--sign",
                        "-",
                        "--timestamp=none",
                        "--identifier",
                        "app.svode.qa.acp-root"
                    ])
                    .arg(executable)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        AcpLaunch {
            program: agent,
            args: vec![replacement.to_str().unwrap().to_owned()],
            cwd: dir,
            ..launch()
        }
    }

    async fn until(condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture condition");
    }

    async fn confirmed_session(
        runtime: &AgentRuntime,
        connection: ConnectionId,
        dir: &Path,
    ) -> SessionKey {
        let key = runtime.new_session(connection, dir, &[]).await.unwrap();
        let mut watch = runtime.watch(&key).unwrap();
        runtime
            .prompt(&key, &[PromptPart::text("confirm")])
            .unwrap();
        follow(&mut watch, idle).await;
        key
    }

    fn begin(runtime: &AgentRuntime, key: &SessionKey, text: &str) -> SessionTurnWitness {
        let writer = runtime.observe_canonical_session_writer(key).unwrap();
        let mut accepted = None;
        let turn = runtime
            .prompt_canonical_observed(
                &writer,
                &[PromptPart::text(text)],
                None,
                None,
                None,
                || true,
                |witness| accepted = Some(witness),
            )
            .unwrap();
        let witness = accepted.unwrap();
        assert_eq!(witness.turn_id(), turn);
        assert!(runtime.is_current_session_turn(&witness));
        witness
    }

    async fn stop(runtime: &AgentRuntime, key: &SessionKey) {
        let mut watch = runtime.watch(key).unwrap();
        runtime.cancel(key).unwrap();
        follow(&mut watch, idle).await;
    }

    fn exclusive_peer(dir: &Path) -> AcpLaunch {
        let mut plan = peer(dir);
        plan.args.push("unique-sessions".into());
        plan.lists_catalog = true;
        plan.read_only_open = true;
        plan.draft_session = DraftSession::Deleted;
        plan
    }

    fn requests(dir: &Path, key: &SessionKey, method: &str) -> Vec<Value> {
        // The isolated fixture reports its own per-process trace name in
        // its synthetic session ID. This is test evidence, not root proof.
        let pid = key
            .session_id
            .strip_prefix('s')
            .unwrap()
            .split('-')
            .next()
            .unwrap();
        std::fs::read_to_string(dir.join(format!("wire-{pid}")))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request["method"] == method)
            .collect()
    }

    fn begin_selected(
        runtime: &AgentRuntime,
        selected: &FirstPromptSelection,
        text: &str,
    ) -> SessionTurnWitness {
        let mut accepted = None;
        let turn = runtime
            .prompt_selected_first(
                selected,
                &[PromptPart::text(text)],
                None,
                None,
                None,
                None,
                None,
                None,
                || Ok(()),
                || true,
                || true,
                |witness, consume| {
                    assert!(consume());
                    accepted = Some(witness.into_turn());
                    Ok(())
                },
            )
            .unwrap();
        let witness = accepted.unwrap();
        assert_eq!(witness.turn_id(), turn);
        assert!(runtime.is_current_session_turn(&witness));
        witness
    }

    fn reject_selected_replay(runtime: &AgentRuntime, selected: &FirstPromptSelection) {
        assert!(
            runtime
                .prompt_selected_first(
                    selected,
                    &[PromptPart::text("replay")],
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    || panic!("replayed selection validation"),
                    || panic!("replayed selection current"),
                    || panic!("replayed selection consume"),
                    |_, _| panic!("replayed selection accepted"),
                )
                .is_err()
        );
    }

    fn continued_peer(dir: &Path, load: bool) -> AcpLaunch {
        let mut plan = peer(dir);
        plan.args.push(
            if load {
                "continued-load"
            } else {
                "continued-resume"
            }
            .into(),
        );
        plan.lists_catalog = true;
        plan.read_only_open = true;
        plan.draft_session = DraftSession::Deleted;
        plan
    }

    async fn trace_pid(runtime: &AgentRuntime, lease: &ConnectionLease) -> u32 {
        // The actual test-owned process, only to read its wire fixture
        // file. Native root evidence still comes from the runtime owner.
        let connection = runtime.connection(lease.connection()).unwrap();
        let mut process = connection.process.lock().await;
        process.as_mut().unwrap().child().id().unwrap()
    }

    fn wire_requests(dir: &Path, pid: u32, method: &str) -> Vec<Value> {
        std::fs::read_to_string(dir.join(format!("wire-{pid}")))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request["method"] == method)
            .collect()
    }

    fn began_continued(
        runtime: &AgentRuntime,
        selected: &ExclusiveContinuedSelection,
        admission: Option<&dyn prompt::PromptAdmission>,
    ) -> SessionTurnWitness {
        let mut accepted = None;
        let turn = runtime
            .prompt_exclusive_continued_observed(
                selected,
                &[PromptPart::text("hold")],
                None,
                None,
                admission,
                || true,
                |witness| accepted = Some(witness),
            )
            .unwrap();
        let witness = accepted.unwrap();
        assert_eq!(witness.turn_id(), turn);
        assert_eq!(witness.session(), selected.session());
        assert!(runtime.is_current_session_turn(&witness));
        witness
    }

    fn reject_continued_replay(runtime: &AgentRuntime, selected: &ExclusiveContinuedSelection) {
        assert!(
            runtime
                .prompt_exclusive_continued_observed(
                    selected,
                    &[PromptPart::text("replay")],
                    None,
                    None,
                    None,
                    || panic!("replayed selection checked host Work"),
                    |_| panic!("replayed selection accepted"),
                )
                .is_err()
        );
    }

    fn refused_open(
        result: Result<ExclusiveContinuedSelection, AgentRuntimeError>,
    ) -> AgentRuntimeError {
        result.err().expect("exclusive opening refused")
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_load_and_resume_keep_canonical_key_and_one_exact_turn() {
        struct Custody(Mutex<Vec<(SessionKey, String)>>);
        impl crate::prompt::PromptAdmission for Custody {
            fn claim(&self, key: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
                self.0.lock().unwrap().push((key.clone(), turn.to_owned()));
                Ok(())
            }
        }
        for load in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let runtime = AgentRuntime::default();
            let plan = continued_peer(dir.path(), load);
            let method = if load {
                "session/load"
            } else {
                "session/resume"
            };
            let key = SessionKey::from_acp(&plan.agent, "canonical-history", plan.acp_id_is_native);
            // Actual ordinary writer of this existing source, then an
            // explicit release. No implicit release or writer migration.
            let ordinary = runtime.acquire(plan.clone()).await.unwrap();
            let ordinary_id = ordinary.connection();
            let ordinary_pid = trace_pid(&runtime, &ordinary).await;
            runtime
                .open_session(
                    ordinary_id,
                    &key,
                    dir.path(),
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed,
                    &[],
                )
                .await
                .unwrap();
            let old_turn = begin(&runtime, &key, "hold");
            until(|| wire_requests(dir.path(), ordinary_pid, "session/prompt").len() == 1).await;
            let old_root = runtime.observe_session_connection_root(&old_turn).unwrap();
            stop(&runtime, &key).await;
            runtime.release_session(&key).await.unwrap();
            assert!(runtime.writers().writer(&key).is_none());
            if load {
                runtime
                    .read_session(ordinary_id, &key, dir.path(), ExternalLiveness::Free, false)
                    .await
                    .unwrap();
                assert!(runtime.writers().writer(&key).is_none());
                assert_eq!(
                    runtime.watch(&key).unwrap().snapshot.writer,
                    WriterState::None
                );
            }

            let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
            let id = lease.connection();
            let pid = trace_pid(&runtime, &lease).await;
            assert_ne!(id, ordinary_id);
            assert_ne!(pid, ordinary_pid);
            // ID-only APIs neither use nor spend this actual selection.
            assert_eq!(
                runtime
                    .open_session(
                        id,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await,
                Err(AgentRuntimeError::ConnectionTaken)
            );
            assert_eq!(
                runtime
                    .read_session(id, &key, dir.path(), ExternalLiveness::Free, false)
                    .await,
                Err(AgentRuntimeError::ConnectionTaken)
            );
            assert_eq!(
                runtime.list_sessions(id).await.unwrap_err(),
                AgentRuntimeError::ConnectionTaken
            );
            assert_eq!(
                runtime.new_session(id, dir.path(), &[]).await.unwrap_err(),
                AgentRuntimeError::ConnectionTaken
            );
            let values = [SettingValue {
                setting: "model".into(),
                value: "next".into(),
            }];
            let selected = runtime
                .open_exclusive_session(
                    &lease,
                    &key,
                    dir.path(),
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed,
                    &values,
                )
                .await
                .unwrap();
            assert_eq!(selected.session(), &key);
            assert_eq!(selected.workdir(), dir.path());
            assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
            assert!(runtime.observe_canonical_session_writer(&key).is_none());
            let snapshot = runtime.watch(&key).unwrap().snapshot;
            assert_eq!(
                snapshot.history.source,
                if load {
                    HistorySource::Replay
                } else {
                    HistorySource::None
                }
            );
            assert_eq!(snapshot.history.available, load);
            assert_eq!(
                snapshot
                    .items
                    .iter()
                    .any(|item| item.summary.contains("Earlier history")),
                load
            );
            assert_eq!(snapshot.settings[0].current_value, "next");
            assert_eq!(snapshot.turn.phase, TurnPhase::None);
            let opened = wire_requests(dir.path(), pid, method);
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0]["params"]["sessionId"], key.session_id);
            assert_eq!(opened[0]["params"]["cwd"], dir.path().to_str().unwrap());
            assert_eq!(
                wire_requests(dir.path(), pid, "session/set_config_option").len(),
                1
            );
            assert!(wire_requests(dir.path(), pid, "session/new").is_empty());
            assert!(wire_requests(dir.path(), pid, "session/prompt").is_empty());
            assert!(wire_requests(dir.path(), pid, "session/list").is_empty());

            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            &lease,
                            &key,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );
            let other = SessionKey::from_acp(&plan.agent, "another", plan.acp_id_is_native);
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            &lease,
                            &other,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );
            assert!(matches!(
                runtime
                    .create_selected_session(&lease, dir.path(), &[], None)
                    .await,
                Err(AgentRuntimeError::ConnectionTaken)
            ));
            let ordinary_witness = runtime.observe_session_writer(id, &key).unwrap();
            assert_eq!(
                runtime.prompt(&key, &[PromptPart::text("neutral")]),
                Err(AgentRuntimeError::WriterRequired)
            );
            assert_eq!(
                runtime.prompt_canonical_observed(
                    &ordinary_witness,
                    &[PromptPart::text("neutral canonical")],
                    None,
                    None,
                    None,
                    || panic!("ordinary continuation checked Work"),
                    |_| panic!("ordinary accepted")
                ),
                Err(AgentRuntimeError::WriterRequired)
            );
            assert!(matches!(
                runtime.prompt_scoped(&lease, &key, &[PromptPart::text("scoped")], None, None),
                Err(AgentRuntimeError::WriterRequired)
            ));

            let custody = Custody(Mutex::new(Vec::new()));
            let turn = began_continued(&runtime, &selected, Some(&custody));
            until(|| wire_requests(dir.path(), pid, "session/prompt").len() == 1).await;
            assert_eq!(
                custody.0.lock().unwrap().as_slice(),
                &[(key.clone(), turn.turn_id().to_owned())]
            );
            let connection = runtime.connection(id).unwrap();
            let session = runtime.session(&key).unwrap();
            let counts = || {
                (
                    connection.holds.load(Ordering::Acquire),
                    Arc::strong_count(&runtime.inner),
                    Arc::strong_count(&connection),
                    Arc::strong_count(&session),
                )
            };
            let before = counts();
            let root = runtime
                .observe_exclusive_session_connection_root(&turn)
                .unwrap();
            let same_root = runtime.observe_session_connection_root(&turn).unwrap();
            assert!(root.root.same_root_generation(&same_root.root));
            assert!(!root.root.same_root_generation(&old_root.root));
            assert!(root.is_for_turn(&turn));
            assert!(!root.is_for_turn(&old_turn));
            assert!(runtime.is_current_exclusive_session_connection_root(&root));
            assert!(!runtime.is_current_session_connection_root(&old_root));
            assert_eq!(
                counts(),
                before,
                "selection and root retain no additional owner"
            );
            assert_eq!(before.0, 1);
            assert_eq!(
                runtime.release_exclusive_continued(&selected).await,
                Err(AgentRuntimeError::TurnActive)
            );
            assert_eq!(
                runtime.release_session(&key).await,
                Err(AgentRuntimeError::ConnectionTaken)
            );
            reject_continued_replay(&runtime, &selected);
            assert!(runtime.is_current_exclusive_session_connection_root(&root));
            stop(&runtime, &key).await;
            assert!(!runtime.is_current_exclusive_session_connection_root(&root));
            reject_continued_replay(&runtime, &selected);
            assert_eq!(wire_requests(dir.path(), pid, "session/prompt").len(), 1);
            runtime
                .release_exclusive_continued(&selected)
                .await
                .unwrap();
            assert!(runtime.writers().writer(&key).is_none());
            assert_eq!(wire_requests(dir.path(), pid, "session/close").len(), 1);
            assert!(wire_requests(dir.path(), pid, "session/delete").is_empty());

            // A new actual acquisition of the same key is distinct; an
            // old selection cannot prompt or close its replacement.
            let replacement = runtime.acquire_exclusive(plan).await.unwrap();
            let replacement_pid = trace_pid(&runtime, &replacement).await;
            let next = runtime
                .open_exclusive_session(
                    &replacement,
                    &key,
                    dir.path(),
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed,
                    &[],
                )
                .await
                .unwrap();
            reject_continued_replay(&runtime, &selected);
            runtime
                .release_exclusive_continued(&selected)
                .await
                .unwrap();
            assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
            assert!(wire_requests(dir.path(), replacement_pid, "session/close").is_empty());
            let later = began_continued(&runtime, &next, None);
            until(|| wire_requests(dir.path(), replacement_pid, "session/prompt").len() == 1).await;
            let later_root = runtime
                .observe_exclusive_session_connection_root(&later)
                .unwrap();
            assert!(!later_root.root.same_root_generation(&root.root));
            assert!(!later_root.is_for_turn(&turn));
            assert!(!runtime.is_current_exclusive_session_connection_root(&root));
            stop(&runtime, &key).await;
            runtime.release_exclusive_continued(&next).await.unwrap();
            runtime.shutdown().await;
        }
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_refuses_live_or_idle_shared_and_exclusive_writers() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = continued_peer(dir.path(), true);
        let key = SessionKey::from_acp(&plan.agent, "shared-canonical", plan.acp_id_is_native);
        let ordinary = runtime.acquire(plan.clone()).await.unwrap();
        runtime
            .open_session(
                ordinary.connection(),
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        let refused_idle = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let idle_pid = trace_pid(&runtime, &refused_idle).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &refused_idle,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::WriterRefused {
                refusal: WriterRefusal::WriterActive {
                    writer: Writer::Acp
                }
            }
        );
        assert!(wire_requests(dir.path(), idle_pid, "session/load").is_empty());
        let shared_turn = begin(&runtime, &key, "hold");
        let refused_active = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let active_pid = trace_pid(&runtime, &refused_active).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &refused_active,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::TurnActive
        );
        assert!(runtime.is_current_session_turn(&shared_turn));
        assert!(wire_requests(dir.path(), active_pid, "session/load").is_empty());
        stop(&runtime, &key).await;
        runtime.release_session(&key).await.unwrap();
        for denied in [&refused_idle, &refused_active] {
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            denied,
                            &key,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );
        }

        let first = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let first_selection = runtime
            .create_selected_session(&first, dir.path(), &[], None)
            .await
            .unwrap();
        let first_key = first_selection.session().clone();
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &first,
                        &first_key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[],
                    )
                    .await
            ),
            AgentRuntimeError::ConnectionTaken
        );
        let first_turn = begin_selected(&runtime, &first_selection, "hold");
        let active = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let active_pid = trace_pid(&runtime, &active).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &active,
                        &first_key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::TurnActive
        );
        assert!(runtime.is_current_session_turn(&first_turn));
        assert!(wire_requests(dir.path(), active_pid, "session/load").is_empty());
        stop(&runtime, &first_key).await;
        let idle = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let idle_pid = trace_pid(&runtime, &idle).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &idle,
                        &first_key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::WriterRefused {
                refusal: WriterRefusal::WriterActive {
                    writer: Writer::Acp
                }
            }
        );
        assert_eq!(runtime.writers().writer(&first_key), Some(Writer::Acp));
        assert!(wire_requests(dir.path(), idle_pid, "session/load").is_empty());
        // A deliberate ordinary release of the already terminal first
        // generation is a fixture precondition, never automatic takeover.
        runtime.release_session(&first_key).await.unwrap();
        let continued = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let selected = runtime
            .open_exclusive_session(
                &continued,
                &first_key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        let competing = runtime.acquire_exclusive(plan).await.unwrap();
        let competing_pid = trace_pid(&runtime, &competing).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &competing,
                        &first_key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::WriterRefused {
                refusal: WriterRefusal::WriterActive {
                    writer: Writer::Acp
                }
            }
        );
        assert!(wire_requests(dir.path(), competing_pid, "session/load").is_empty());
        // The old first-selection witness cannot consume the newly
        // reopened actual canonical generation, even under the same key.
        reject_selected_replay(&runtime, &first_selection);
        let continued_turn = began_continued(&runtime, &selected, None);
        assert!(runtime.is_current_session_turn(&continued_turn));
        stop(&runtime, &first_key).await;
        runtime
            .release_exclusive_continued(&selected)
            .await
            .unwrap();
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_refuses_foreign_lease_wrong_key_and_unknown_writer_policy()
    {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let foreign = AgentRuntime::default();
        let plan = continued_peer(dir.path(), true);
        let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let foreign_lease = foreign.acquire_exclusive(plan.clone()).await.unwrap();
        assert_eq!(lease.connection(), foreign_lease.connection());
        let key = SessionKey::from_acp(&plan.agent, "known-session", plan.acp_id_is_native);
        let pid = trace_pid(&runtime, &lease).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &foreign_lease,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::ConnectionNotFound
        );
        assert!(wire_requests(dir.path(), pid, "session/load").is_empty());
        let foreign_selected = foreign
            .open_exclusive_session(
                &foreign_lease,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        let selected = runtime
            .open_exclusive_session(
                &lease,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        reject_continued_replay(&runtime, &foreign_selected);
        assert_eq!(
            runtime.release_exclusive_continued(&foreign_selected).await,
            Err(AgentRuntimeError::WriterRequired)
        );
        assert!(wire_requests(dir.path(), pid, "session/prompt").is_empty());
        let current = began_continued(&runtime, &selected, None);
        assert!(runtime.is_current_session_turn(&current));
        stop(&runtime, &key).await;
        runtime
            .release_exclusive_continued(&selected)
            .await
            .unwrap();
        foreign
            .release_exclusive_continued(&foreign_selected)
            .await
            .unwrap();
        foreign.shutdown().await;

        for (liveness, unknown, refusal) in [
            (
                ExternalLiveness::Unknown,
                UnknownLiveness::NotConfirmed,
                WriterRefusal::ConfirmationRequired,
            ),
            (
                ExternalLiveness::ExternalActive,
                UnknownLiveness::Confirmed,
                WriterRefusal::ExternalActive,
            ),
        ] {
            let refused = runtime.acquire_exclusive(plan.clone()).await.unwrap();
            let pid = trace_pid(&runtime, &refused).await;
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(&refused, &key, dir.path(), liveness, unknown, &[])
                        .await
                ),
                AgentRuntimeError::WriterRefused { refusal }
            );
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            &refused,
                            &key,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );
            assert!(wire_requests(dir.path(), pid, "session/load").is_empty());
        }
        let tty = runtime
            .writers()
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .unwrap();
        let refused = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let pid = trace_pid(&runtime, &refused).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &refused,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::WriterRefused {
                refusal: WriterRefusal::WriterActive {
                    writer: Writer::Pty
                }
            }
        );
        assert!(wire_requests(dir.path(), pid, "session/load").is_empty());
        assert_eq!(runtime.writers().writer(&key), Some(Writer::Pty));
        drop(tty);
        let wrong = SessionKey::from_acp("foreign-agent", "wrong", plan.acp_id_is_native);
        let refused = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let pid = trace_pid(&runtime, &refused).await;
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &refused,
                        &wrong,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::SessionNotFound
        );
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &refused,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::ConnectionTaken
        );
        assert!(wire_requests(dir.path(), pid, "session/load").is_empty());

        // Existing explicit unknown-liveness confirmation remains an
        // opening policy, not native root/turn or provider authority.
        let confirmed = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let accepted = runtime
            .open_exclusive_session(
                &confirmed,
                &key,
                dir.path(),
                ExternalLiveness::Unknown,
                UnknownLiveness::Confirmed,
                &[],
            )
            .await
            .unwrap();
        assert!(runtime.observe_canonical_session_writer(&key).is_none());
        runtime
            .release_exclusive_continued(&accepted)
            .await
            .unwrap();
        let ordinary = runtime.acquire(plan).await.unwrap();
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &ordinary,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::ConnectionTaken
        );
        runtime
            .open_session(
                ordinary.connection(),
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        assert!(runtime.observe_canonical_session_writer(&key).is_some());
        reject_continued_replay(&runtime, &selected);
        runtime
            .release_exclusive_continued(&selected)
            .await
            .unwrap();
        assert!(runtime.observe_canonical_session_writer(&key).is_some());
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_actual_open_setting_and_prompt_refusals_spend_selection_and_clean_up()
     {
        struct Refuse;
        impl crate::prompt::PromptAdmission for Refuse {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                Err(AgentRuntimeError::SessionOrigin {
                    message: "fixture custody refused".into(),
                })
            }
        }
        for load in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let runtime = AgentRuntime::default();
            let plan = continued_peer(dir.path(), load);
            let method = if load {
                "session/load"
            } else {
                "session/resume"
            };
            let failed_key =
                SessionKey::from_acp(&plan.agent, "refuse-wire", plan.acp_id_is_native);
            let key = SessionKey::from_acp(&plan.agent, "known", plan.acp_id_is_native);
            let refused = runtime.acquire_exclusive(plan.clone()).await.unwrap();
            let pid = trace_pid(&runtime, &refused).await;
            assert!(matches!(
                runtime
                    .open_exclusive_session(
                        &refused,
                        &failed_key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await,
                Err(AgentRuntimeError::Agent { .. })
            ));
            assert!(runtime.writers().writer(&failed_key).is_none());
            assert_eq!(wire_requests(dir.path(), pid, method).len(), 1);
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            &refused,
                            &key,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );

            let refused = runtime.acquire_exclusive(plan.clone()).await.unwrap();
            let pid = trace_pid(&runtime, &refused).await;
            let setting = [SettingValue {
                setting: "model".into(),
                value: "missing".into(),
            }];
            assert!(matches!(
                runtime
                    .open_exclusive_session(
                        &refused,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &setting
                    )
                    .await,
                Err(AgentRuntimeError::SettingRefused {
                    reason: SettingRefusal::NotDeclared,
                    ..
                })
            ));
            assert!(runtime.writers().writer(&key).is_none());
            assert_eq!(wire_requests(dir.path(), pid, method).len(), 1);
            assert_eq!(wire_requests(dir.path(), pid, "session/close").len(), 1);
            assert!(wire_requests(dir.path(), pid, "session/prompt").is_empty());
            assert!(wire_requests(dir.path(), pid, "session/delete").is_empty());
            assert_eq!(
                refused_open(
                    runtime
                        .open_exclusive_session(
                            &refused,
                            &key,
                            dir.path(),
                            ExternalLiveness::Free,
                            UnknownLiveness::NotConfirmed,
                            &[]
                        )
                        .await
                ),
                AgentRuntimeError::ConnectionTaken
            );
            for custody in [false, true] {
                let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
                let pid = trace_pid(&runtime, &lease).await;
                let selected = runtime
                    .open_exclusive_session(
                        &lease,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[],
                    )
                    .await
                    .unwrap();
                assert!(
                    runtime
                        .prompt_exclusive_continued_observed(
                            &selected,
                            &[PromptPart::text("refused")],
                            None,
                            None,
                            custody.then_some(&Refuse as &dyn crate::prompt::PromptAdmission),
                            || custody,
                            |_| panic!("refused selection accepted")
                        )
                        .is_err()
                );
                assert!(wire_requests(dir.path(), pid, "session/prompt").is_empty());
                reject_continued_replay(&runtime, &selected);
                // Spent before custody/acceptance is not an idle old
                // accepted generation that a later host turn may retire.
                assert!(runtime.observe_idle_exclusive_writer(&key).is_err());
                assert_eq!(
                    runtime.watch(&key).unwrap().snapshot.turn.phase,
                    TurnPhase::None
                );
                runtime
                    .release_exclusive_continued(&selected)
                    .await
                    .unwrap();
                assert!(runtime.writers().writer(&key).is_none());
                assert_eq!(wire_requests(dir.path(), pid, "session/close").len(), 1);
                assert!(wire_requests(dir.path(), pid, "session/delete").is_empty());
                assert!(wire_requests(dir.path(), pid, "session/new").is_empty());
            }
            runtime.shutdown().await;
        }
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_exact_idle_retirement_wins_before_provider_close_await() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = continued_peer(dir.path(), true);
        let lease = runtime.acquire_exclusive(plan).await.unwrap();
        let pid = trace_pid(&runtime, &lease).await;
        let key = SessionKey::from_acp("scripted", "canonical-idle", false);
        let selected = runtime
            .open_exclusive_session(
                &lease,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        assert!(runtime.observe_idle_exclusive_writer(&key).is_err());
        std::fs::write(dir.path().join("pause-close"), b"").unwrap();
        let mut release = Box::pin(runtime.release_exclusive_continued(&selected));
        tokio::select! {
            result = &mut release => panic!("close gate not reached: {result:?}"),
            _ = until(|| wire_requests(dir.path(), pid, "session/close").len() == 1) => {}
        }
        assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
        reject_continued_replay(&runtime, &selected);
        assert_eq!(
            runtime.release_exclusive_continued(&selected).await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        assert_eq!(
            runtime.release_session(&key).await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        assert!(wire_requests(dir.path(), pid, "session/prompt").is_empty());
        std::fs::write(dir.path().join("allow-close"), b"").unwrap();
        release.await.unwrap();
        assert!(runtime.writers().writer(&key).is_none());
        runtime
            .release_exclusive_continued(&selected)
            .await
            .unwrap();
        assert_eq!(wire_requests(dir.path(), pid, "session/close").len(), 1);
        assert!(wire_requests(dir.path(), pid, "session/delete").is_empty());
        assert!(wire_requests(dir.path(), pid, "session/new").is_empty());
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_continued_closed_root_or_unsupported_open_never_retries_acquisition()
    {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = continued_peer(dir.path(), true);
        let key = SessionKey::from_acp(&plan.agent, "retired-canonical", plan.acp_id_is_native);
        let closed = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let closed_pid = trace_pid(&runtime, &closed).await;
        let stale = runtime
            .open_exclusive_session(
                &closed,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        runtime.close_connection(closed.connection()).await.unwrap();
        assert!(runtime.writers().writer(&key).is_none());
        reject_continued_replay(&runtime, &stale);
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &closed,
                        &key,
                        dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::ConnectionClosed
        );
        assert!(wire_requests(dir.path(), closed_pid, "session/prompt").is_empty());
        assert!(wire_requests(dir.path(), closed_pid, "session/new").is_empty());

        let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let pid = trace_pid(&runtime, &lease).await;
        let selected = runtime
            .open_exclusive_session(
                &lease,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        reject_continued_replay(&runtime, &stale);
        runtime.release_exclusive_continued(&stale).await.unwrap();
        let mut witness = None;
        runtime
            .prompt_exclusive_continued_observed(
                &selected,
                &[PromptPart::text("exit-root")],
                None,
                None,
                None,
                || true,
                |turn| witness = Some(turn),
            )
            .unwrap();
        let witness = witness.unwrap();
        until(|| dir.path().join("ready").exists()).await;
        let root = runtime
            .observe_exclusive_session_connection_root(&witness)
            .unwrap();
        let connection = runtime.connection(lease.connection()).unwrap();
        let root_exit = connection
            .process
            .lock()
            .await
            .as_ref()
            .unwrap()
            .root_exit();
        std::fs::write(dir.path().join("go"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(5), root_exit)
            .await
            .unwrap();
        assert!(!runtime.is_current_exclusive_session_connection_root(&root));
        assert!(
            runtime
                .observe_exclusive_session_connection_root(&witness)
                .is_none()
        );
        until(|| {
            runtime.connection_status(lease.connection()).unwrap().state == ConnectionState::Closed
                && runtime.writers().writer(&key).is_none()
        })
        .await;
        assert_eq!(wire_requests(dir.path(), pid, "session/prompt").len(), 1);
        assert!(wire_requests(dir.path(), pid, "session/new").is_empty());
        reject_continued_replay(&runtime, &selected);

        let fresh = runtime.acquire_exclusive(plan).await.unwrap();
        let fresh_pid = trace_pid(&runtime, &fresh).await;
        let reopened = runtime
            .open_exclusive_session(
                &fresh,
                &key,
                dir.path(),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[],
            )
            .await
            .unwrap();
        runtime
            .release_exclusive_continued(&selected)
            .await
            .unwrap();
        reject_continued_replay(&runtime, &selected);
        assert!(wire_requests(dir.path(), fresh_pid, "session/prompt").is_empty());
        assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
        runtime
            .release_exclusive_continued(&reopened)
            .await
            .unwrap();

        let unsupported_dir = tempfile::tempdir().unwrap();
        let unsupported = runtime
            .acquire_exclusive(peer(unsupported_dir.path()))
            .await
            .unwrap();
        assert_eq!(
            refused_open(
                runtime
                    .open_exclusive_session(
                        &unsupported,
                        &key,
                        unsupported_dir.path(),
                        ExternalLiveness::Free,
                        UnknownLiveness::NotConfirmed,
                        &[]
                    )
                    .await
            ),
            AgentRuntimeError::OpenUnsupported
        );
        assert!(matches!(
            runtime
                .create_selected_session(&unsupported, unsupported_dir.path(), &[], None)
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        ));
        assert!(runtime.writers().writer(&key).is_none());
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_acquisition_separates_identical_launches_and_admits_one_selected_turn()
     {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::new(RuntimeConfig {
            connection_idle: Duration::from_secs(2),
            ..Default::default()
        });
        let plan = exclusive_peer(dir.path());
        assert!(!plan.session_per_connection && !plan.keeps_loaded_sessions);
        let a = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let b = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let a_id = a.connection();
        let b_id = b.connection();
        assert_ne!(a_id, b_id);
        assert!(runtime.catalog_connections().is_empty());
        assert!(runtime.inner.slots.lock().unwrap().is_empty());

        // Neutral check/acquire use a different, ordinary launch-plan
        // owner even while both exclusive processes are running.
        assert!(matches!(
            runtime.check(plan.clone()).await,
            AgentCheck::Ready { .. }
        ));
        assert!(a.is_open() && b.is_open());
        let pooled = runtime.acquire(plan.clone()).await.unwrap();
        let same = runtime.acquire(plan.clone()).await.unwrap();
        let ordinary_id = pooled.connection();
        assert_eq!(ordinary_id, same.connection());
        assert_ne!(ordinary_id, a_id);
        assert_ne!(ordinary_id, b_id);
        assert_eq!(
            runtime.catalog_connections(),
            vec![CatalogConnection {
                connection: ordinary_id,
                agent: plan.agent.clone(),
            }]
        );
        assert!(
            runtime
                .list_sessions(ordinary_id)
                .await
                .unwrap()
                .sessions
                .is_empty()
        );
        let direct = runtime.connect(plan.clone()).await.unwrap();
        assert!(
            runtime
                .list_sessions(direct)
                .await
                .unwrap()
                .sessions
                .is_empty()
        );
        runtime.close_connection(direct).await.unwrap();

        let wrong = SessionKey::from_acp(&plan.agent, "wrong", plan.acp_id_is_native);
        // All guessed-ID acquisition/read routes deny *before* any
        // provider session call, even before a selection is made.
        assert_eq!(
            runtime
                .new_session(a_id, dir.path(), &[])
                .await
                .unwrap_err(),
            AgentRuntimeError::ConnectionTaken
        );
        assert_eq!(
            runtime
                .new_draft_session(a_id, dir.path())
                .await
                .unwrap_err(),
            AgentRuntimeError::ConnectionTaken
        );
        assert_eq!(
            runtime.list_sessions(a_id).await.unwrap_err(),
            AgentRuntimeError::ConnectionTaken
        );
        assert_eq!(
            runtime
                .list_folder_sessions(a_id, dir.path())
                .await
                .unwrap_err(),
            AgentRuntimeError::ConnectionTaken
        );
        assert_eq!(
            runtime
                .open_session(
                    a_id,
                    &wrong,
                    dir.path(),
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed,
                    &[]
                )
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        assert_eq!(
            runtime
                .read_session(a_id, &wrong, dir.path(), ExternalLiveness::Free, false)
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        let launch_claim = runtime
            .writers()
            .claim_launch("exclusive-not-routine", Writer::Acp)
            .unwrap();
        assert_eq!(
            runtime
                .new_launch_session(a_id, dir.path(), &LaunchValues::default(), launch_claim)
                .await
                .unwrap_err()
                .error,
            AgentRuntimeError::ConnectionTaken
        );

        // Equal numeric IDs from another runtime do not hand off the
        // actual first selection or spend this runtime's reservation.
        let foreign = AgentRuntime::default();
        let foreign_lease = foreign.acquire_exclusive(plan.clone()).await.unwrap();
        assert_eq!(foreign_lease.connection(), a_id);
        assert!(matches!(
            runtime
                .create_selected_session(&foreign_lease, dir.path(), &[], None)
                .await,
            Err(AgentRuntimeError::ConnectionNotFound)
        ));
        foreign.shutdown().await;

        let first = runtime
            .create_selected_session(&a, dir.path(), &[], None)
            .await
            .unwrap();
        let (b_key, second) = runtime
            .new_draft_session_selected(&b, dir.path())
            .await
            .unwrap();
        let second = second.unwrap();
        assert_eq!(&b_key, second.session());
        assert_ne!(first.session(), second.session());
        assert!(matches!(
            runtime
                .create_selected_session(&a, dir.path(), &[], None)
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        ));
        assert!(matches!(
            runtime.new_draft_session_selected(&b, dir.path()).await,
            Err(AgentRuntimeError::ConnectionTaken)
        ));
        assert_eq!(
            runtime.apply_before_first_prompt(&b_key, &[]).await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        runtime
            .apply_selected_first_values(&second, &[], &|| true)
            .await
            .unwrap();
        assert_eq!(
            runtime.prompt(first.session(), &[PromptPart::text("neutral")]),
            Err(AgentRuntimeError::WriterRequired)
        );
        assert!(matches!(
            runtime.prompt_scoped(
                &a,
                first.session(),
                &[PromptPart::text("scoped")],
                None,
                None
            ),
            Err(AgentRuntimeError::WriterRequired)
        ));
        reject_selected_replay(&foreign, &first);
        assert!(requests(dir.path(), first.session(), "session/prompt").is_empty());

        let ordinary_key = confirmed_session(&runtime, ordinary_id, dir.path()).await;
        let ordinary_turn = begin(&runtime, &ordinary_key, "hold");
        let first_turn = begin_selected(&runtime, &first, "hold");
        let second_turn = begin_selected(&runtime, &second, "hold");
        until(|| {
            [&ordinary_key, first.session(), second.session()]
                .iter()
                .all(|key| dir.path().join(&key.session_id).exists())
        })
        .await;
        let connection = runtime.connection(a_id).unwrap();
        let session = runtime.session(first.session()).unwrap();
        let counts = || {
            (
                connection.holds.load(Ordering::Acquire),
                Arc::strong_count(&runtime.inner),
                Arc::strong_count(&connection),
                Arc::strong_count(&session),
            )
        };
        let before = counts();
        let first_root = runtime
            .observe_exclusive_session_connection_root(&first_turn)
            .unwrap();
        let same_root = runtime
            .observe_session_connection_root(&first_turn)
            .unwrap();
        let second_root = runtime
            .observe_exclusive_session_connection_root(&second_turn)
            .unwrap();
        let neutral_root = runtime
            .observe_session_connection_root(&ordinary_turn)
            .unwrap();
        assert!(runtime.is_current_exclusive_session_connection_root(&first_root));
        assert!(runtime.is_current_exclusive_session_connection_root(&second_root));
        assert!(first_root.is_for_turn(&first_turn));
        assert!(second_root.is_for_turn(&second_turn));
        assert!(!first_root.is_for_turn(&second_turn));
        assert!(!second_root.is_for_turn(&first_turn));
        assert!(!first_root.is_for_turn(&ordinary_turn));
        assert!(!neutral_root.is_for_turn(&first_turn));
        assert!(first_root.root.same_root_generation(&same_root.root));
        assert!(!first_root.root.same_root_generation(&second_root.root));
        assert!(!first_root.root.same_root_generation(&neutral_root.root));
        assert!(!second_root.root.same_root_generation(&neutral_root.root));
        assert!(
            runtime
                .observe_exclusive_session_connection_root(&ordinary_turn)
                .is_none()
        );
        assert!(!runtime.is_current_exclusive_session_connection_root(&neutral_root));
        assert!(
            foreign
                .observe_exclusive_session_connection_root(&first_turn)
                .is_none()
        );
        assert!(!foreign.is_current_exclusive_session_connection_root(&first_root));
        assert_eq!(counts(), before, "weak observation adds no owner or lease");
        assert_eq!(before.0, 1);
        for selected in [&first, &second] {
            assert_eq!(
                requests(dir.path(), selected.session(), "session/new").len(),
                1
            );
            assert_eq!(
                requests(dir.path(), selected.session(), "session/prompt").len(),
                1
            );
            for method in ["session/list", "session/load", "session/delete"] {
                assert!(requests(dir.path(), selected.session(), method).is_empty());
            }
            reject_selected_replay(&runtime, selected);
        }
        let first_writer = runtime
            .observe_session_writer(a_id, first.session())
            .unwrap();
        assert!(
            runtime
                .observe_canonical_session_writer(first.session())
                .is_none()
        );
        {
            let _busy = connection.process.lock().await;
            assert!(!runtime.is_current_exclusive_session_connection_root(&first_root));
            assert!(
                runtime
                    .observe_exclusive_session_connection_root(&first_turn)
                    .is_none()
            );
        }
        stop(&runtime, first.session()).await;
        assert!(!runtime.is_current_exclusive_session_connection_root(&first_root));
        assert!(
            runtime
                .observe_exclusive_session_connection_root(&first_turn)
                .is_none()
        );
        assert!(runtime.is_current_exclusive_session_connection_root(&second_root));
        reject_selected_replay(&runtime, &first);
        assert_eq!(
            runtime.prompt(first.session(), &[PromptPart::text("second")]),
            Err(AgentRuntimeError::WriterRequired)
        );
        assert_eq!(
            runtime.prompt_canonical_observed(
                &first_writer,
                &[PromptPart::text("second managed")],
                None,
                None,
                None,
                || panic!("continuation check"),
                |_| panic!("continuation accepted")
            ),
            Err(AgentRuntimeError::WriterRequired)
        );
        assert_eq!(
            requests(dir.path(), first.session(), "session/prompt").len(),
            1
        );

        // Closing the actual connection ends its turn; even with the
        // explicit selection and observation still held, neither revives.
        runtime.close_connection(b_id).await.unwrap();
        assert!(!runtime.is_current_exclusive_session_connection_root(&second_root));
        reject_selected_replay(&runtime, &second);
        assert!(matches!(
            runtime
                .create_selected_session(&b, dir.path(), &[], None)
                .await,
            Err(AgentRuntimeError::ConnectionClosed)
        ));
        assert_eq!(
            requests(dir.path(), second.session(), "session/prompt").len(),
            1
        );

        // Ordinary continuation still admits another turn on its own
        // pooled connection. Exclusive observations retain no lifetime.
        stop(&runtime, &ordinary_key).await;
        let ordinary_again = begin(&runtime, &ordinary_key, "hold");
        assert!(runtime.is_current_session_turn(&ordinary_again));
        stop(&runtime, &ordinary_key).await;
        drop(session);
        drop(connection);
        drop(a);
        until(|| runtime.connection_status(a_id).unwrap().state == ConnectionState::Closed).await;
        assert!(!runtime.is_current_exclusive_session_connection_root(&first_root));
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_refusal_spends_selection_and_deletes_only_its_own_draft() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = exclusive_peer(dir.path());
        runtime
            .inner
            .add_pending_deletion(&plan.agent, "older-draft");
        let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let (key, selected) = runtime
            .new_draft_session_selected(&lease, dir.path())
            .await
            .unwrap();
        let selected = selected.unwrap();
        assert!(requests(dir.path(), &key, "session/delete").is_empty());
        let mut offered = None;
        let refused = AgentRuntimeError::SessionOrigin {
            message: "fixture refuses Work".into(),
        };
        assert_eq!(
            runtime.prompt_selected_first(
                &selected,
                &[PromptPart::text("refused")],
                None,
                None,
                None,
                None,
                None,
                None,
                || Ok(()),
                || true,
                || panic!("refused selection not consumed"),
                |witness, _| {
                    offered = Some(witness.into_turn());
                    Err(refused.clone())
                },
            ),
            Err(refused)
        );
        let offered = offered.unwrap();
        assert!(!runtime.is_current_session_turn(&offered));
        assert!(
            runtime
                .observe_exclusive_session_connection_root(&offered)
                .is_none()
        );
        reject_selected_replay(&runtime, &selected);
        assert_eq!(
            runtime.prompt(&key, &[PromptPart::text("ordinary")]),
            Err(AgentRuntimeError::WriterRequired)
        );
        assert!(matches!(
            runtime
                .create_selected_session(&lease, dir.path(), &[], None)
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        ));
        assert!(requests(dir.path(), &key, "session/prompt").is_empty());
        assert_eq!(
            runtime
                .apply_selected_first_values(&selected, &[], &|| true)
                .await,
            Err(AgentRuntimeError::ConnectionTaken)
        );
        runtime.release_selected_first(&selected).await.unwrap();
        assert!(
            runtime
                .session(&key)
                .unwrap()
                .writer
                .lock()
                .unwrap()
                .is_none()
        );
        assert_eq!(requests(dir.path(), &key, "session/close").len(), 1);
        let deleted = requests(dir.path(), &key, "session/delete");
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0]["params"]["sessionId"], key.session_id);
        assert_eq!(runtime.inner.pending_deletions.lock().unwrap().len(), 1);
        assert_eq!(
            runtime.inner.pending_deletions.lock().unwrap()[0].session_id,
            "older-draft"
        );

        // The next ordinary connection still performs the unrelated
        // pending draft maintenance; it was never run on this work root.
        let ordinary = runtime.acquire(plan).await.unwrap();
        until(|| runtime.inner.pending_deletions.lock().unwrap().is_empty()).await;
        assert_ne!(ordinary.connection(), lease.connection());
        assert!(requests(dir.path(), &key, "session/prompt").is_empty());
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_initialization_failure_uses_existing_connection_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = peer(dir.path());
        let mut refused = plan.clone();
        refused.args.push("fixture-invalid".into()); // exits before ACP initialize
        let error = runtime.acquire_exclusive(refused).await.unwrap_err();
        let AgentRuntimeError::Initialize { connection, .. } = error else {
            panic!("unexpected initialization error: {error}");
        };
        assert_eq!(
            runtime.connection_status(connection).unwrap().state,
            ConnectionState::Closed
        );
        assert!(
            runtime
                .connection(connection)
                .unwrap()
                .process
                .lock()
                .await
                .is_none()
        );
        assert!(runtime.inner.slots.lock().unwrap().is_empty());
        let ordinary = runtime.acquire(plan).await.unwrap();
        assert!(ordinary.is_open());
        assert_ne!(ordinary.connection(), connection);
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_exclusive_root_and_selection_retire_on_real_root_exit() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = peer(dir.path());
        let lease = runtime.acquire_exclusive(plan.clone()).await.unwrap();
        let selected = runtime
            .create_selected_session(&lease, dir.path(), &[], None)
            .await
            .unwrap();
        let turn = begin_selected(&runtime, &selected, "exit-root");
        until(|| dir.path().join("ready").exists()).await;
        let root = runtime
            .observe_exclusive_session_connection_root(&turn)
            .unwrap();
        let connection = runtime.connection(lease.connection()).unwrap();
        let root_exit = connection
            .process
            .lock()
            .await
            .as_ref()
            .unwrap()
            .root_exit();
        std::fs::write(dir.path().join("go"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(5), root_exit)
            .await
            .unwrap();
        assert!(!runtime.is_current_exclusive_session_connection_root(&root));
        assert!(
            runtime
                .observe_exclusive_session_connection_root(&turn)
                .is_none()
        );
        until(|| {
            runtime.connection_status(lease.connection()).unwrap().state == ConnectionState::Closed
        })
        .await;
        let fresh = runtime.acquire_exclusive(plan).await.unwrap();
        let replacement = runtime
            .create_selected_session(&fresh, dir.path(), &[], None)
            .await
            .unwrap();
        assert_eq!(replacement.session(), selected.session());
        reject_selected_replay(&runtime, &selected);
        let new_turn = begin_selected(&runtime, &replacement, "hold");
        until(|| dir.path().join("1").exists()).await;
        let new_root = runtime
            .observe_exclusive_session_connection_root(&new_turn)
            .unwrap();
        assert!(!new_root.root.same_root_generation(&root.root));
        assert!(!runtime.is_current_exclusive_session_connection_root(&root));
        assert!(runtime.is_current_exclusive_session_connection_root(&new_root));
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_connection_root_tracks_exact_turn_not_pooled_work_and_adds_no_holds() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::new(RuntimeConfig {
            // Native executable startup under concurrent compile/sign
            // fixtures need not complete inside an 80ms idle budget.
            connection_idle: Duration::from_secs(2),
            ..Default::default()
        });
        let plan = peer(dir.path());
        let lease = runtime.acquire(plan.clone()).await.unwrap();
        let second_lease = runtime.acquire(plan).await.unwrap();
        let id = lease.connection();
        assert_eq!(second_lease.connection(), id);
        let first = confirmed_session(&runtime, id, dir.path()).await;
        let second = confirmed_session(&runtime, id, dir.path()).await;
        assert_ne!(first, second);
        let first_turn = begin(&runtime, &first, "hold");
        let second_turn = begin(&runtime, &second, "hold");
        until(|| dir.path().join("1").exists() && dir.path().join("2").exists()).await;

        let connection = runtime.connection(id).unwrap();
        let session = runtime.session(&first).unwrap();
        let counts = || {
            (
                connection.holds.load(Ordering::Acquire),
                Arc::strong_count(&runtime.inner),
                Arc::strong_count(&connection),
                Arc::strong_count(&session),
            )
        };
        let before = counts();
        let first_root = runtime
            .observe_session_connection_root(&first_turn)
            .unwrap();
        let second_root = runtime
            .observe_session_connection_root(&second_turn)
            .unwrap();
        assert!(runtime.is_current_session_connection_root(&first_root));
        assert!(runtime.is_current_session_connection_root(&second_root));
        assert_eq!(
            counts(),
            before,
            "observations retain no strong owners or leases"
        );
        assert!(first_root.root.same_root_generation(&second_root.root));
        assert_ne!(first_root.turn.session(), second_root.turn.session());
        assert_ne!(first_root.turn.turn_id(), second_root.turn.turn_id());

        // Even an actual separate runtime with the same numeric connection
        // ID and canonical session key cannot adopt the observation.
        let other_dir = tempfile::tempdir().unwrap();
        let foreign = AgentRuntime::default();
        let foreign_lease = foreign.acquire(peer(other_dir.path())).await.unwrap();
        assert_eq!(foreign_lease.connection(), id);
        let foreign_key = confirmed_session(&foreign, id, other_dir.path()).await;
        assert_eq!(foreign_key, first);
        let foreign_turn = begin(&foreign, &foreign_key, "hold");
        until(|| other_dir.path().join("1").exists()).await;
        let foreign_root = foreign
            .observe_session_connection_root(&foreign_turn)
            .unwrap();
        assert!(!foreign_root.root.same_root_generation(&first_root.root));
        assert!(foreign_root.is_for_turn(&foreign_turn));
        assert!(!first_root.is_for_turn(&foreign_turn));
        assert!(!foreign_root.is_for_turn(&first_turn));
        assert!(!foreign.is_current_session_connection_root(&first_root));
        assert!(
            foreign
                .observe_session_connection_root(&first_turn)
                .is_none()
        );
        assert!(!runtime.is_current_session_connection_root(&foreign_root));
        foreign.shutdown().await;

        {
            // Contended/unknown tree evidence denies without waiting,
            // even while the exact current writer and turn remain live.
            let _busy = connection.process.lock().await;
            assert!(runtime.is_current_session_turn(&first_turn));
            assert!(
                runtime
                    .observe_session_connection_root(&first_turn)
                    .is_none()
            );
            assert!(!runtime.is_current_session_connection_root(&first_root));
        }
        assert!(runtime.is_current_session_connection_root(&first_root));
        stop(&runtime, &first).await;
        assert!(!runtime.is_current_session_connection_root(&first_root));
        assert!(
            runtime
                .observe_session_connection_root(&first_turn)
                .is_none()
        );
        assert!(runtime.is_current_session_connection_root(&second_root));

        let later = begin(&runtime, &first, "hold");
        until(|| {
            std::fs::read_to_string(dir.path().join("1"))
                .is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        let later_root = runtime.observe_session_connection_root(&later).unwrap();
        assert!(later_root.root.same_root_generation(&first_root.root));
        assert!(later_root.is_for_turn(&later));
        assert!(!first_root.is_for_turn(&later));
        assert!(!later_root.is_for_turn(&first_turn));
        assert!(!runtime.is_current_session_connection_root(&first_root));
        assert!(runtime.is_current_session_connection_root(&later_root));
        stop(&runtime, &first).await;
        stop(&runtime, &second).await;
        drop(session);
        drop(connection);
        drop(second_lease);
        drop(lease);
        until(|| {
            runtime
                .connection_status(id)
                .is_none_or(|status| status.state == ConnectionState::Closed)
        })
        .await;
        assert!(!runtime.is_current_session_connection_root(&later_root));
        assert!(!runtime.is_current_session_connection_root(&second_root));
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_connection_root_cannot_be_reminted_after_exec_in_same_owned_child() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let lease = runtime.acquire(peer(dir.path())).await.unwrap();
        let key = confirmed_session(&runtime, lease.connection(), dir.path()).await;
        let turn = begin(&runtime, &key, "switch");
        until(|| dir.path().join("ready").exists()).await;
        let observed = runtime.observe_session_connection_root(&turn).unwrap();
        let connection = runtime.connection(lease.connection()).unwrap();
        std::fs::write(dir.path().join("go"), b"").unwrap();
        // Actual new loaded image in this same owned child. The fixture
        // leaves the stdio pipes open and the projection's turn active.
        until(|| dir.path().join("switched").exists()).await;
        let replacement = connection
            .process
            .lock()
            .await
            .as_ref()
            .unwrap()
            .observe_root_generation()
            .unwrap();
        assert!(!observed.root.same_root_generation(&replacement));
        assert!(runtime.is_current_session_turn(&turn));
        assert!(!runtime.is_current_session_connection_root(&observed));
        assert!(runtime.observe_session_connection_root(&turn).is_none());
        // The exact old image may return via exec on the same PID. That
        // does not revive the already retired initialized root evidence.
        std::fs::write(dir.path().join("back"), b"").unwrap();
        until(|| dir.path().join("returned").exists()).await;
        let returned = connection
            .process
            .lock()
            .await
            .as_ref()
            .unwrap()
            .observe_root_generation()
            .unwrap();
        assert!(!replacement.same_root_generation(&returned));
        assert!(runtime.is_current_session_turn(&turn));
        assert!(connection.initialized_root.lock().unwrap().is_none());
        assert!(!runtime.is_current_session_connection_root(&observed));
        assert!(runtime.observe_session_connection_root(&turn).is_none());
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_connection_root_rejects_actual_root_exit_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let plan = peer(dir.path());
        let lease = runtime.acquire(plan.clone()).await.unwrap();
        let id = lease.connection();
        let key = confirmed_session(&runtime, id, dir.path()).await;
        let turn = begin(&runtime, &key, "exit-root");
        until(|| dir.path().join("ready").exists()).await;
        let observed = runtime.observe_session_connection_root(&turn).unwrap();
        let connection = runtime.connection(id).unwrap();
        let root_exit = {
            let process = connection.process.lock().await;
            process.as_ref().unwrap().root_exit()
        };
        std::fs::write(dir.path().join("go"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(5), root_exit)
            .await
            .unwrap();
        assert!(!runtime.is_current_session_connection_root(&observed));
        assert!(runtime.observe_session_connection_root(&turn).is_none());
        until(|| runtime.connection_status(id).unwrap().state == ConnectionState::Closed).await;

        // Actual replacement with the identical plan and key is a fresh
        // session/writer/connection generation, not a revived old turn.
        let next = runtime.acquire(plan).await.unwrap();
        assert_ne!(next.connection(), id);
        let reopened = confirmed_session(&runtime, next.connection(), dir.path()).await;
        assert_eq!(reopened, key);
        let later = begin(&runtime, &reopened, "hold");
        until(|| dir.path().join("1").exists()).await;
        let later_root = runtime.observe_session_connection_root(&later).unwrap();
        assert!(!later_root.root.same_root_generation(&observed.root));
        assert!(runtime.is_current_session_connection_root(&later_root));
        assert!(!runtime.is_current_session_connection_root(&observed));
        runtime.shutdown().await;
    }

    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_connection_root_rejects_actual_transport_closure_and_absent_native_root() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::default();
        let lease = runtime.acquire(peer(dir.path())).await.unwrap();
        let key = confirmed_session(&runtime, lease.connection(), dir.path()).await;
        let turn = begin(&runtime, &key, "close-wire");
        until(|| dir.path().join("ready").exists()).await;
        let observed = runtime.observe_session_connection_root(&turn).unwrap();
        let connection = runtime.connection(lease.connection()).unwrap();
        std::fs::write(dir.path().join("go"), b"").unwrap();
        until(|| connection.rpc.while_open(|| ()).is_none()).await;
        assert!(!runtime.is_current_session_connection_root(&observed));
        assert!(runtime.observe_session_connection_root(&turn).is_none());
        runtime.shutdown().await;

        // An existing live canonical turn on an attach-only transport
        // still cannot manufacture native process evidence.
        let runtime = AgentRuntime::default();
        let (id, key, mut agent) = session(&runtime).await;
        confirm_session_writer(&runtime, id, &key, &mut agent).await;
        let turn = begin(&runtime, &key, "hold");
        agent.expect("session/prompt").await;
        assert!(runtime.is_current_session_turn(&turn));
        assert!(runtime.observe_session_connection_root(&turn).is_none());
        runtime.shutdown().await;
    }

    #[cfg(target_os = "macos")]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn native_connection_root_scoped_live_turn_is_not_cessation_evidence() {
        // Each case has its own actual initialized scoped connection.
        // Contention at pre-sample leaves an accepted turn with unknown
        // evidence, never a later substituted sample in its receipt.
        for expect_root in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let runtime = AgentRuntime::default();
            let claim = runtime
                .writers()
                .claim_launch("native-root-fixture", Writer::Acp)
                .unwrap();
            let lease = runtime
                .connect_prepared(peer(dir.path()), ExecutionScopePlan::new(), |_| {
                    std::future::ready(Ok(()))
                })
                .await
                .unwrap();
            let key = runtime
                .new_launch_session(
                    lease.connection(),
                    dir.path(),
                    &LaunchValues::default(),
                    claim,
                )
                .await
                .unwrap();
            let connection = runtime.connection(lease.connection()).unwrap();
            let contended = if expect_root {
                None
            } else {
                Some(connection.process.lock().await)
            };
            let mut acceptance = None;
            let prompt = runtime
                .prompt_scoped_once_observed(
                    &lease,
                    &key,
                    &[PromptPart::text("hold")],
                    None,
                    None,
                    |receipt| {
                        assert!(!receipt.is_exclusive());
                        assert_eq!(receipt.native_root().is_some(), expect_root);
                        acceptance = Some(receipt);
                        Ok(())
                    },
                )
                .map_err(|rejection| rejection.into_parts().0)
                .unwrap();
            drop(contended);
            let acceptance = acceptance.unwrap();
            let turn = acceptance.turn();
            until(|| dir.path().join("1").exists()).await;
            let scope = lease.execution_scope().unwrap();
            assert_eq!(turn.execution_scope(), Some(scope.observation()));
            assert!(runtime.is_current_session_turn(turn));
            if let Some(root) = acceptance.native_root() {
                assert!(root.is_for_turn(turn));
                assert!(runtime.is_current_session_connection_root(root));
            }
            // The live initialized root may now be observed by the older
            // evidence API, but never changes the accepted pre-sample.
            assert!(runtime.observe_session_connection_root(turn).is_some());
            assert_eq!(acceptance.native_root().is_some(), expect_root);
            assert!(scope.confirmed_cessation().is_none());
            runtime.cancel(&key).unwrap();
            let receipt = scoped_terminal(prompt).await.unwrap();
            assert_eq!(receipt.outcome(), StopReason::Cancelled);
            assert!(receipt.scope().confirmed_cessation().is_none());
            if let Some(root) = acceptance.native_root() {
                assert!(!runtime.is_current_session_connection_root(root));
            }
            assert!(runtime.observe_session_connection_root(turn).is_none());
            runtime.shutdown().await;
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_no_send_opt_in_seals_only_exact_original_unprompted_session() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let (ready, ready_key, ready_trace) =
        scoped_fixture(&runtime, dir.path(), "ready-refusal").await;
    let (attempt, attempt_key, attempt_trace) =
        scoped_fixture(&runtime, dir.path(), "attempt-refusal").await;
    assert!(
        runtime
            .abort_scoped_before_prompt(&attempt, &ready_key)
            .is_none()
    );
    let direct = runtime
        .abort_scoped_before_prompt(&ready, &ready_key)
        .unwrap();
    assert!(direct.is_for(&runtime, &ready, &ready_key));
    assert!(!direct.is_for(&runtime, &attempt, &ready_key));
    assert_eq!(
        direct.scope().observation(),
        ready.execution_scope().unwrap().observation()
    );
    assert!(
        runtime
            .abort_scoped_before_prompt(&ready, &ready_key)
            .is_none()
    );
    assert!(
        runtime
            .prompt_scoped(
                &ready,
                &ready_key,
                &[PromptPart::text("replay")],
                None,
                None
            )
            .is_err()
    );
    assert!(
        runtime
            .prompt(&ready_key, &[PromptPart::text("ordinary bypass")])
            .is_err()
    );
    assert_eq!(received_prompts(&ready_trace), 0);

    let refusal = runtime
        .prompt_scoped_once_observed(
            &attempt,
            &attempt_key,
            &[PromptPart::text("actual refusal")],
            None,
            None,
            |_| Err(AgentRuntimeError::WriterRequired),
        )
        .err()
        .unwrap();
    let (error, proof) = refusal.into_parts();
    assert!(matches!(error, AgentRuntimeError::WriterRequired));
    let proof = proof.expect("actual current pre-task rejection sealed");
    assert!(proof.is_for(&runtime, &attempt, &attempt_key));
    assert!(!proof.is_for(&runtime, &ready, &attempt_key));
    assert!(
        runtime
            .abort_scoped_before_prompt(&attempt, &attempt_key)
            .is_none()
    );
    let duplicate = runtime
        .prompt_scoped_once(
            &attempt,
            &attempt_key,
            &[PromptPart::text("duplicate")],
            None,
            None,
        )
        .err()
        .unwrap();
    assert!(duplicate.into_parts().1.is_none(), "no new refusal proof");
    assert_eq!(received_prompts(&attempt_trace), 0);
    runtime.close_connection(ready.connection()).await.unwrap();
    runtime
        .close_connection(attempt.connection())
        .await
        .unwrap();
    assert!(proof.is_for(&runtime, &attempt, &attempt_key));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_no_send_opt_in_cannot_infer_refusal_from_active_or_closed_session() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::default();
    let (lease, key, trace) = scoped_fixture(&runtime, dir.path(), "already-accepted").await;
    let observer = observed(&runtime);
    let accepted = runtime
        .prompt_scoped(&lease, &key, &[PromptPart::text("complete")], None, None)
        .unwrap();
    observer.until(1).await;
    let rejection = runtime
        .prompt_scoped_once(
            &lease,
            &key,
            &[PromptPart::text("another attempt")],
            None,
            None,
        )
        .err()
        .unwrap();
    let (error, proof) = rejection.into_parts();
    assert!(matches!(error, AgentRuntimeError::TurnActive));
    assert!(proof.is_none());
    assert!(runtime.abort_scoped_before_prompt(&lease, &key).is_none());
    observer.release.add_permits(1);
    let receipt = scoped_terminal(accepted).await.unwrap();
    assert_eq!(receipt.origin(), ScopedTerminalOrigin::ProtocolResponse);
    assert_eq!(receipt.outcome(), StopReason::EndTurn);
    assert_eq!(received_prompts(&trace), 1);
    assert!(runtime.abort_scoped_before_prompt(&lease, &key).is_none());
    runtime.close_connection(lease.connection()).await.unwrap();
    let error = runtime
        .prompt_scoped_once(&lease, &key, &[PromptPart::text("closed")], None, None)
        .err()
        .unwrap();
    assert!(error.into_parts().1.is_none());
}

#[tokio::test]
async fn retired_exclusive_connection_revokes_managed_token_immediately() {
    let runtime = AgentRuntime::default();
    let plan = launch();
    let (client_io, agent_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (agent_read, agent_write) = tokio::io::split(agent_io);
    let token = "exclusive-managed-token-1".to_owned();
    let id = runtime.attach(
        &plan,
        client_read,
        client_write,
        None,
        true,
        Some(token.clone()),
    );
    let connection = runtime.connection(id).unwrap();
    let mut agent = ScriptedAgent {
        lines: BufReader::new(agent_read).lines(),
        output: agent_write,
    };
    let (init_result, ()) = tokio::join!(
        runtime.initialize(&connection),
        agent.initialize(json!({ "loadSession": true }))
    );
    init_result.unwrap();
    let lease = ConnectionLease::new(id, connection.clone());

    assert!(runtime.is_live_managed_token(&token));

    let key = SessionKey::from_acp(&plan.agent, "ex-1", plan.acp_id_is_native);
    let (opened, ()) = tokio::join!(
        runtime.open_exclusive_session(
            &lease,
            &key,
            &plan.cwd,
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
            &[],
        ),
        async {
            let req = agent.expect("session/load").await;
            agent.reply(&req, json!({})).await;
        }
    );
    let selected = opened.unwrap();
    let mut observed = None;
    let prompt_req = tokio::spawn(async move {
        let req = agent.expect("session/prompt").await;
        agent.reply(&req, json!({ "stopReason": "end_turn" })).await;
        agent
    });
    runtime
        .prompt_exclusive_continued_observed(
            &selected,
            &[PromptPart::text("turn 1")],
            None,
            None,
            None,
            || true,
            |witness| observed = Some(witness),
        )
        .unwrap();
    let witness = observed.unwrap();
    assert!(runtime.is_live_managed_token(&token));
    let _agent = prompt_req.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.is_current_session_turn(&witness) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!runtime.is_current_managed_token(&witness, &token));
    assert!(runtime.is_live_managed_token(&token));

    let idle = runtime
        .observe_idle_exclusive_writer(&key)
        .unwrap()
        .expect("idle exclusive writer");
    runtime.retire_idle_exclusive_writer(&idle).await.unwrap();

    // Even before the retired connection's process closes on idle sweep,
    // its managed token is permanently revoked.
    assert!(connection.is_open());
    assert!(!runtime.is_live_managed_token(&token));
    assert!(!runtime.is_current_managed_token(&witness, &token));
    drop(lease);
}
