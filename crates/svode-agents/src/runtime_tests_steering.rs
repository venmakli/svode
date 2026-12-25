use super::*;

async fn start(
    runtime: &AgentRuntime,
    agent: &str,
    supported: Value,
    purpose: ConnectionPurpose,
) -> (SessionTurnWitness, ScriptedAgent, Value) {
    let (id, mut peer) = attached_for(
        runtime,
        &AcpLaunch {
            agent: agent.into(),
            ..launch()
        },
        purpose,
    );
    let pin = crate::adapters::adapter_pin(
        AgentAdapterKind::from_id(agent).unwrap_or(AgentAdapterKind::Codex),
    )
    .unwrap();
    let (key, ()) = tokio::join!(runtime.new_session(id, Path::new("/project"), &[]), async {
        let init = peer.expect("initialize").await;
        assert_eq!(
            init["params"]["clientCapabilities"].get("subagents"),
            (purpose == ConnectionPurpose::Delegation)
                .then(|| json!({}))
                .as_ref()
        );
        let mut response =
            json!({"protocolVersion":1, "agentInfo":{"name":pin.package,"version":pin.version}});
        if !supported.is_null() {
            response["_meta"] = json!({"steering":{"supported":supported}});
        }
        peer.reply(&init, response).await;
        let new = peer.expect("session/new").await;
        peer.reply(&new, json!({"sessionId":"s1"})).await;
    });
    let key = key.unwrap();
    let turn_id = runtime.prompt(&key, &[PromptPart::text("first")]).unwrap();
    let prompt = peer.expect("session/prompt").await;
    let writer = runtime.observe_session_writer(id, &key).unwrap();
    (SessionTurnWitness { writer, turn_id }, peer, prompt)
}

#[tokio::test]
async fn steering_requires_current_interactive_pin_and_positive_declaration() {
    use ConnectionPurpose::{Interactive, Routine};
    let runtime = AgentRuntime::default();
    for (agent, flag, purpose, expected) in [
        ("codex", json!(true), Interactive, true),
        ("codex", Value::Null, Interactive, false),
        ("codex", json!("true"), Interactive, false),
        ("codex", json!(true), Routine, false),
        ("scripted", json!(true), Interactive, false),
        ("pi", json!(true), Interactive, true),
        ("claude-code", json!(true), Interactive, true),
    ] {
        let (turn, mut peer, _) = start(&runtime, agent, flag, purpose).await;
        assert_eq!(runtime.supports_steering(&turn), expected);
        if !expected {
            assert_eq!(
                runtime
                    .steer(&turn, &[PromptPart::text("no")])
                    .await
                    .unwrap(),
                SteerOutcome::Unavailable
            );
        }
        peer.silent().await;
        runtime
            .close_connection(turn.writer.connection_id)
            .await
            .unwrap();
        assert!(!runtime.supports_steering(&turn));
    }
}

#[tokio::test]
async fn steering_matches_only_message_identity_in_either_order_in_one_turn() {
    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    turns.release.add_permits(1);
    let (turn, mut peer, prompt) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Interactive,
    )
    .await;
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    let parts = [PromptPart::text("a"), PromptPart::text("b")];
    for (id, first) in [("early", true), ("late", false), ("unmatched", true)] {
        let echo = json!({"sessionUpdate":"user_message_chunk","messageId":id,"content":{"type":"text","text":"ab"}});
        let (result, ()) = tokio::join!(runtime.steer(&turn, &parts), async {
            let request = peer.expect("_session/steering").await;
            assert_eq!(
                request["params"],
                json!({
                    "sessionId":"s1","prompt":[{"type":"text","text":"a"},{"type":"text","text":"b"}],
                    "_meta":{"steering":{"idleBehavior":"promptRequired"}}
                })
            );
            if first {
                peer.update("s1", echo.clone()).await;
            }
            let mut response = json!({"outcome":"injected"});
            if id != "unmatched" {
                response["messageId"] = json!(id);
            }
            peer.reply(&request, response).await;
        });
        assert_eq!(result.unwrap(), SteerOutcome::Injected);
        if !first {
            peer.update("s1", echo).await;
        }
    }
    peer.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    follow(&mut subscription, idle).await;
    turns.until(2).await;
    assert_eq!(
        turns.events(),
        [("began".into(), None), ("ended".into(), None)]
    );
    let items = subscription.snapshot.items;
    assert!(
        items
            .iter()
            .all(|item| item.turn_id.as_deref() == Some(turn.turn_id()))
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .count(),
        4
    );
    for id in ["early", "late", "unmatched"] {
        assert_eq!(
            items.iter().find(|item| item.id == id).unwrap().summary,
            "ab"
        );
    }
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(&item.kind,ItemKind::Generic{label} if label=="✓ ab"))
            .count(),
        1
    );
    assert_eq!(
        runtime.steer(&turn, &parts).await.unwrap(),
        SteerOutcome::Unavailable
    );
    peer.silent().await;
}

#[tokio::test]
async fn steering_never_falls_back_to_prompt_or_cancel_after_refusal() {
    let runtime = AgentRuntime::default();
    let (turn, mut peer, _) =
        start(&runtime, "pi", json!(true), ConnectionPurpose::Interactive).await;
    let parts = [PromptPart::text("keep")];
    for (outcome, expected) in [
        ("promptRequired", SteerOutcome::PromptRequired),
        ("failed", SteerOutcome::Refused),
        ("other", SteerOutcome::Unknown),
    ] {
        let (result, ()) = tokio::join!(runtime.steer(&turn, &parts), async {
            let request = peer.expect("_session/steering").await;
            peer.reply(&request, json!({"outcome":outcome})).await;
        });
        assert_eq!(result.unwrap(), expected);
    }
    assert!(!runtime.supports_steering(&turn));
    assert_eq!(
        runtime
            .subscribe(turn.session())
            .unwrap()
            .snapshot
            .items
            .len(),
        1
    );
    peer.silent().await;
}

#[tokio::test]
async fn steering_blocks_next_turn_until_late_reply_even_after_caller_detaches() {
    let runtime = AgentRuntime::default();
    let (turn, mut peer, prompt) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Interactive,
    )
    .await;
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    let parts = [PromptPart::text("late")];
    let request = tokio::select! {
        _ = runtime.steer(&turn,&parts) => panic!("no response yet"),
        request = peer.expect("_session/steering") => request,
    };
    peer.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    peer.silent().await;
    assert_eq!(
        runtime.prompt(turn.session(), &parts),
        Err(AgentRuntimeError::TurnActive)
    );
    assert_eq!(
        runtime.steer(&turn, &parts).await.unwrap(),
        SteerOutcome::Unavailable
    );
    peer.reply(&request, json!({"outcome":"injected"})).await;
    follow(&mut subscription, idle).await;
    assert!(
        subscription
            .snapshot
            .items
            .iter()
            .any(|item| item.summary == "late" && item.turn_id.as_deref() == Some(turn.turn_id()))
    );
    peer.silent().await;
    runtime.prompt(turn.session(), &parts).unwrap();
    peer.expect("session/prompt").await;
    assert_eq!(
        runtime.steer(&turn, &parts).await.unwrap(),
        SteerOutcome::Unavailable
    );
    peer.silent().await;
}

#[tokio::test]
async fn steering_disconnect_is_unknown_without_retry() {
    let runtime = AgentRuntime::default();
    let (turn, mut peer, _) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Interactive,
    )
    .await;
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    let parts = [PromptPart::text("maybe")];
    let (result, ()) = tokio::join!(runtime.steer(&turn, &parts), async {
        peer.expect("_session/steering").await;
        peer.silent().await;
        drop(peer);
    });
    assert_eq!(result.unwrap(), SteerOutcome::Unknown);
    follow(&mut subscription, idle).await;
    assert!(!runtime.supports_steering(&turn));
    assert!(
        !subscription
            .snapshot
            .items
            .iter()
            .any(|item| item.summary == "maybe")
    );
}

#[tokio::test]
async fn steering_timeout_preserves_admission_fence_and_allows_stop_and_disconnect() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        request_timeout: Duration::from_millis(250),
        ..RuntimeConfig::default()
    });
    let (turn, mut peer, prompt) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Interactive,
    )
    .await;
    let parts = [PromptPart::text("unconfirmed")];
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    let (result, _) = tokio::join!(
        runtime.steer(&turn, &parts),
        peer.expect("_session/steering")
    );
    assert_eq!(result.unwrap(), SteerOutcome::Unknown);
    assert!(runtime.cancel_current_turn(&turn));
    peer.expect("session/cancel").await;
    peer.reply(&prompt, json!({"stopReason":"cancelled"})).await;
    peer.silent().await;
    assert_eq!(
        runtime.prompt(turn.session(), &parts),
        Err(AgentRuntimeError::TurnActive)
    );
    runtime
        .close_connection(turn.writer.connection_id)
        .await
        .unwrap();
    follow(&mut subscription, idle).await;
    assert!(!runtime.supports_steering(&turn));
}

#[tokio::test]
async fn steering_refuses_pending_permission_and_incompatible_rpc_method() {
    let runtime = AgentRuntime::default();
    let (turn, mut peer, _) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Interactive,
    )
    .await;
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    let parts = [PromptPart::text("not now")];
    peer.send(permission(json!("p"))).await;
    let pending = until_pending(&mut subscription).await;
    assert_eq!(
        runtime.steer(&turn, &parts).await.unwrap(),
        SteerOutcome::Unavailable
    );
    peer.silent().await;
    runtime
        .answer(
            turn.session(),
            &pending.id,
            InteractionAnswer::Option {
                option_id: "reject".into(),
            },
        )
        .unwrap();
    let reply = peer.recv().await;
    assert_eq!(reply["id"], "p");
    let (result, ()) = tokio::join!(runtime.steer(&turn, &parts), async {
        let request = peer.expect("_session/steering").await;
        peer.send(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"method not found"}})).await;
    });
    assert_eq!(result.unwrap(), SteerOutcome::Refused);
    assert!(!runtime.supports_steering(&turn));
    peer.silent().await;
}

#[tokio::test]
async fn air_child_question_blocks_steering_without_granting_a_stop() {
    let runtime = AgentRuntime::default();
    let (turn, mut peer, _) = start(
        &runtime,
        "codex",
        json!(true),
        ConnectionPurpose::Delegation,
    )
    .await;
    let mut subscription = runtime.subscribe(turn.session()).unwrap();
    peer.update(
        "s1",
        json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"kid","capabilities":{}}),
    )
    .await;
    let mut request: Value = serde_json::from_str(&question(json!(55))).unwrap();
    request["params"]["sessionId"] = json!("kid");
    peer.send(request).await;
    let pending = until_pending(&mut subscription).await;
    let row = &subscription.snapshot.assignments[0];
    assert!(row.waiting && !row.can_cancel);
    assert!(!runtime.cancel_for_replacement(&turn));
    assert!(
        !runtime
            .cancel_child(turn.session(), "kid", &row.id)
            .unwrap()
    );
    assert_eq!(
        runtime
            .steer(&turn, &[PromptPart::text("wait")])
            .await
            .unwrap(),
        SteerOutcome::Unavailable
    );
    peer.silent().await;
    peer.update("s1",json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"kid","state":"cancelled"})).await;
    let reply = peer.recv().await;
    assert_eq!(reply["id"], 55);
    assert_eq!(reply["result"]["action"], "cancel");
    assert_eq!(
        runtime.answer(turn.session(), &pending.id, InteractionAnswer::Decline),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Cancelled)
        })
    );
    peer.silent().await;
}
