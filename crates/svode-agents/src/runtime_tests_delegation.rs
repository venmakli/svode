use super::*;
use crate::activity::DelegateState;

fn work(runtime: &AgentRuntime, key: &SessionKey, child: &str) -> String {
    runtime
        .watch(key)
        .unwrap()
        .snapshot
        .assignments
        .into_iter()
        .rev()
        .find(|row| row.child == child)
        .map(|row| row.id)
        .expect("known assignment")
}

fn child(id: &str, state: &str) -> Value {
    json!({"sessionUpdate":"subagent_update","sessionId":id,"state":{"state":state}})
}

fn stopped(id: &str, reason: &str) -> Value {
    json!({"sessionUpdate":"subagent_update","sessionId":id,"state":{"state":"idle","stopReason":reason}})
}

async fn sync(agent: &mut ScriptedAgent, sub: &mut SessionSubscription, title: &str) {
    agent
        .update(
            &sub.snapshot.session.session_id,
            json!({"sessionUpdate":"session_info_update","title":title}),
        )
        .await;
    follow(sub, |snapshot| snapshot.title.as_deref() == Some(title)).await;
}

#[tokio::test]
async fn interleaved_feeds_remain_scoped_across_turn_end_and_reassignment() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut sub, prompt) = start_turn(&runtime).await;
    agent.update("bad", agent_chunk("lost")).await;
    agent.update("s1", child("a", "running")).await;
    agent.update("a", child("g", "running")).await;
    agent.update("g", child("a", "idle")).await;
    agent.update("a", child("s1", "idle")).await;
    agent.update("s1", child("g", "idle")).await;
    agent.update("a", tool_call("t", "a")).await;
    agent.update("s1", child("b", "running")).await;
    let mut link = tool_call("t", "s1");
    link["content"]
        .as_array_mut()
        .unwrap()
        .extend(["a", "b"].map(|id| json!({"type":"session","sessionId":id})));
    agent.update("s1", link).await;
    agent.update("s1", child("c", "running")).await;
    agent.update("s1", child("b", "requires_action")).await;
    agent.update("s1", child("b", "running")).await;
    for id in ["b", "g", "c"] {
        agent.update(id, tool_call("t", id)).await;
    }
    for id in ["s1", "a", "b", "c", "g"] {
        agent
            .update(
                id,
                json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed"}),
            )
            .await;
        agent.update(id,json!({"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":id}})).await;
    }
    for (id, used) in [("s1", 100), ("g", 20)] {
        agent
            .update(
                id,
                json!({"sessionUpdate":"usage_update","used":used,"size":1000}),
            )
            .await;
    }
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    follow(&mut sub, idle).await;
    let original_turn = runtime
        .interactive_session(&key)
        .unwrap()
        .latest
        .unwrap()
        .id;
    assert_eq!(sub.snapshot.assignments.len(), 4);
    assert_eq!(sub.snapshot.usage.as_ref().unwrap().used, 100);
    assert_eq!(
        runtime
            .subscribe_child(&key, &work(&runtime, &key, "g"))
            .unwrap()
            .snapshot
            .usage
            .unwrap()
            .used,
        20
    );
    let rows = &sub.snapshot.assignments;
    assert_eq!(rows[0].group, rows[2].group);
    assert_eq!(rows[0].group, rows[3].group);
    assert_eq!(rows[1].parent, "a");
    assert!(
        rows.iter()
            .all(|r| r.state == DelegateState::Running && r.actions == 1)
    );
    assert!(
        matches!(&sub.snapshot.items.iter().find(|i|i.id=="t").unwrap().kind,ItemKind::ToolCall{sessions,..} if sessions==&["a","b"])
    );
    assert_eq!(runtime.sessions().len(), 1);
    for id in ["a", "b", "c", "g"] {
        let feed = runtime
            .subscribe_child(&key, &work(&runtime, &key, id))
            .unwrap()
            .snapshot;
        assert_eq!(feed.items.len(), 2);
        assert_eq!(feed.items[1].summary, id);
        assert_eq!(
            runtime
                .child_detail(&key, &work(&runtime, &key, id), "t")
                .unwrap(),
            DetailOutcome::Available {
                blocks: vec![DetailBlock::Text { text: id.into() }]
            }
        );
    }
    let mut a = runtime
        .subscribe_child(&key, &work(&runtime, &key, "a"))
        .unwrap();
    agent
        .update(
            "s1",
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","content":[]}),
        )
        .await;
    agent.update("a",json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"private"}})).await;
    for (id, reason) in [("a", "end_turn"), ("b", "error"), ("c", "cancelled")] {
        agent.update("s1", stopped(id, reason)).await;
    }
    agent.update("a", stopped("g", "max_tokens")).await;
    agent.update("s1", stopped("a", "end_turn")).await;
    agent.update("s1", child("a", "running")).await;
    agent.update("a", tool_call("other", "no answer")).await;
    agent.update("s1", stopped("a", "end_turn")).await;
    sync(&mut agent, &mut sub, "after").await;
    let observed = runtime.interactive_session(&key).unwrap();
    assert!(observed.active.is_none());
    assert_eq!(observed.latest.unwrap().id, original_turn);
    let rows = &sub.snapshot.assignments;
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].preview.as_deref(), Some("a"));
    assert_eq!(rows[4].preview, None);
    assert_eq!(rows[0].number, rows[4].number);
    assert_ne!(rows[0].group, rows[4].group);
    assert_eq!(
        rows[1].state,
        DelegateState::Idle(Some(StopReason::MaxTokens))
    );
    assert_eq!(rows[2].state, DelegateState::Idle(Some(StopReason::Error)));
    assert_eq!(
        rows[3].state,
        DelegateState::Idle(Some(StopReason::Cancelled))
    );
    assert_eq!(sub.snapshot.turn.last_outcome, Some(StopReason::EndTurn));
    assert!(
        matches!(&sub.snapshot.items.iter().find(|i|i.id=="t").unwrap().kind,ItemKind::ToolCall{sessions,..} if sessions.is_empty())
    );
    follow(&mut a, |s| s.items.len() == 4).await;
    assert_eq!(
        a.snapshot.items.last().unwrap().turn_id.as_ref(),
        Some(&rows[4].id)
    );
    assert_eq!(
        a.snapshot,
        runtime
            .subscribe_child(&key, &work(&runtime, &key, "a"))
            .unwrap()
            .snapshot
    );
    assert_eq!(sub.snapshot, runtime.subscribe(&key).unwrap().snapshot);
}

#[tokio::test]
async fn air_and_directed_messages_do_not_imply_echoes_or_grants() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut sub, _) = start_turn_of(&runtime, "codex").await;
    agent.update("s1",json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"kid","name":"read","task":"find","capabilities":{}})).await;
    agent.update("kid",json!({"sessionUpdate":"session_message","messageId":"m","senderSessionId":"s1","content":[{"type":"text","text":"before"}]})).await;
    agent.update("kid",json!({"sessionUpdate":"session_message","messageId":"m","content":[{"type":"text","text":"A"},{"type":"text","text":"B"}]})).await;
    agent.update("kid",json!({"sessionUpdate":"session_message_chunk","messageId":"m","content":{"type":"text","text":"C"}})).await;
    agent
        .update(
            "kid",
            json!({"sessionUpdate":"session_message","messageId":"m","recipientSessionId":"kid"}),
        )
        .await;
    agent.update("s1",json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"kid","state":"disconnected"})).await;
    sync(&mut agent, &mut sub, "done").await;
    let kid = &sub.snapshot.assignments[0];
    assert_eq!(kid.state, DelegateState::Unknown);
    assert!(!kid.can_cancel);
    assert!(sub.snapshot.items.iter().all(|item| item.id != "m"));
    let feed = runtime
        .subscribe_child(&key, &work(&runtime, &key, "kid"))
        .unwrap()
        .snapshot;
    assert_eq!(feed.items.len(), 1);
    assert_eq!(feed.items[0].summary, "ABC");
    assert!(
        matches!(&feed.items[0].kind,ItemKind::Directed{sender,recipient,..} if sender.as_deref()==Some("s1") && recipient.as_deref()==Some("kid"))
    );
}

#[tokio::test]
async fn load_has_a_wire_boundary_and_resume_publishes_only_after_success() {
    let runtime = AgentRuntime::default();
    let key = SessionKey::from_acp("scripted", "s7", false);
    let mut old = None;
    let mut rejected = None;
    for (method, fail) in [
        ("session/load", false),
        ("session/resume", true),
        ("session/resume", false),
    ] {
        let (id, mut agent) = attached(&runtime);
        let load = method == "session/load";
        let (result, ()) = tokio::join!(
            runtime.open_session(
                id,
                &key,
                Path::new("/project"),
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
                &[]
            ),
            async {
                agent
                    .initialize(json!({"loadSession":load,"sessionCapabilities":{"resume":{}}}))
                    .await;
                let request = agent.expect(method).await;
                let mut start = child("x", "running");
                start["capabilities"] = json!({"cancel":{}});
                agent.update("s7", start).await;
                agent.update("x", agent_chunk("one")).await;
                agent.update("x", agent_chunk("two")).await;
                if load {
                    agent.update("s7", stopped("y", "error")).await;
                }
                if fail {
                    agent.send(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"no"}})).await;
                } else {
                    agent.reply(&request, json!({})).await;
                    if load {
                        agent.update("s7", child("z", "running")).await;
                    }
                }
            }
        );
        if fail {
            assert!(result.is_err());
            rejected = Some((runtime.connection(id).unwrap(), agent));
            assert_eq!(
                runtime.subscribe(&key).unwrap().snapshot,
                old.clone().unwrap()
            );
            continue;
        }
        result.unwrap();
        let mut sub = runtime.subscribe(&key).unwrap();
        sync(&mut agent, &mut sub, "open").await;
        let row = &sub.snapshot.assignments[0];
        let feed = runtime
            .subscribe_child(&key, &work(&runtime, &key, "x"))
            .unwrap()
            .snapshot;
        assert!(!feed.history.available);
        assert_eq!(feed.items[0].summary, "onetwo");
        if load {
            assert_eq!(row.state, DelegateState::Unknown);
            assert!(!row.current && !row.can_cancel && row.started_ms.is_none());
            assert_eq!(
                sub.snapshot.assignments[1].state,
                DelegateState::Idle(Some(StopReason::Error))
            );
            assert_eq!(sub.snapshot.assignments[2].state, DelegateState::Running);
            runtime.close_connection(id).await.unwrap();
            old = Some(runtime.subscribe(&key).unwrap().snapshot);
            assert_eq!(
                old.as_ref().unwrap().assignments[2].state,
                DelegateState::Unknown
            );
        } else {
            let previous = &old.as_ref().unwrap().assignments[0].id;
            assert!(runtime.subscribe_child(&key, previous).is_err());
            let (stale, _agent) = rejected.take().unwrap();
            for (session, update) in [("s7", stopped("x", "error")), ("x", agent_chunk("stale"))] {
                handle(
                    &stale,
                    Incoming::Notification {
                        method: acp::SESSION_UPDATE.into(),
                        params: json!({"sessionId":session,"update":update}),
                    },
                );
            }
            assert_eq!(runtime.subscribe(&key).unwrap().snapshot, sub.snapshot);
            assert_eq!(
                runtime
                    .subscribe_child(&key, &work(&runtime, &key, "x"))
                    .unwrap()
                    .snapshot,
                feed
            );
            assert_eq!(sub.snapshot.assignments.len(), 1);
            assert!(row.current && row.can_cancel && row.started_ms.is_some());
            assert_eq!(row.state, DelegateState::Running);
        }
    }
}

#[tokio::test]
async fn two_roots_cannot_steal_each_others_addresses() {
    let runtime = AgentRuntime::default();
    let (id, root, mut agent) = session(&runtime).await;
    let (second, ()) = tokio::join!(runtime.new_session(id, Path::new("/project"), &[]), async {
        let request = agent.expect("session/new").await;
        agent.reply(&request, json!({"sessionId":"s2"})).await;
    });
    let second = second.unwrap();
    let mut sub = runtime.subscribe(&root).unwrap();
    agent.update("s1", child("s2", "running")).await;
    agent.update("s1", child("a", "running")).await;
    agent.update("s2", child("a", "running")).await;
    agent.update("s2", agent_chunk("neighbor")).await;
    agent.update("a", agent_chunk("own")).await;
    sync(&mut agent, &mut sub, "ready").await;
    assert_eq!(sub.snapshot.assignments.len(), 1);
    assert_eq!(
        runtime
            .subscribe_child(&root, &work(&runtime, &root, "a"))
            .unwrap()
            .snapshot
            .items[0]
            .summary,
        "own"
    );
    assert!(
        runtime
            .subscribe_child(&second, &work(&runtime, &root, "a"))
            .is_err()
    );
    let other = runtime.subscribe(&second).unwrap().snapshot;
    assert!(other.assignments.is_empty());
    assert_eq!(other.items[0].summary, "neighbor");
    let (collision, ()) =
        tokio::join!(runtime.new_session(id, Path::new("/project"), &[]), async {
            let request = agent.expect("session/new").await;
            agent.reply(&request, json!({"sessionId":"a"})).await;
        });
    assert!(matches!(collision, Err(AgentRuntimeError::Protocol { .. })));
    assert!(
        runtime
            .subscribe_child(&root, &work(&runtime, &root, "a"))
            .is_ok()
    );
}

#[tokio::test]
async fn tree_shares_history_and_detail_limits_without_forgetting_ownership() {
    let runtime = runtime_with(Retention {
        session_items: 5,
        session_bytes: 2048,
        process_detail: 8,
        ..Retention::default()
    });
    let (_, root, mut agent) = session(&runtime).await;
    let mut sub = runtime.subscribe(&root).unwrap();
    agent.update("s1", child("kid", "running")).await;
    agent.update("kid", child("nested", "running")).await;
    agent
        .update("kid", tool_call("t", "more than eight bytes"))
        .await;
    sync(&mut agent, &mut sub, "step1").await;
    assert_eq!(
        runtime
            .child_detail(&root, &work(&runtime, &root, "kid"), "t")
            .unwrap(),
        DetailOutcome::Unavailable {
            reason: UnavailableReason::Released
        }
    );
    agent.update("s1", stopped("kid", "end_turn")).await;
    agent.update("s1", child("kid", "running")).await;
    for index in 0..15 {
        agent
            .update("kid", tool_call(&format!("t{index}"), "x"))
            .await;
    }
    agent
        .update(
            "kid",
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t0","status":"completed"}),
        )
        .await;
    agent.update("s1", child("nested", "idle")).await;
    agent.update("nested", child("kid", "idle")).await;
    agent.update("nested", agent_chunk(&"a".repeat(4096))).await;
    sync(&mut agent, &mut sub, "step2").await;
    let rows = &sub.snapshot.assignments;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].actions, 15);
    assert!(rows.iter().all(|row| row.state == DelegateState::Running));
    assert!(sub.snapshot.history.truncated_items.is_some());
    let kid = runtime
        .subscribe_child(&root, &work(&runtime, &root, "kid"))
        .unwrap()
        .snapshot;
    let nested = runtime
        .subscribe_child(&root, &work(&runtime, &root, "nested"))
        .unwrap()
        .snapshot;
    assert!(kid.history.truncated_items.is_some());
    assert!(nested.history.truncated_items.is_some());
    assert!(kid.items.len() + nested.items.len() + rows.len() + sub.snapshot.items.len() <= 5);
    assert_eq!(sub.snapshot, runtime.subscribe(&root).unwrap().snapshot);
}

fn addressed(mut request: Value, child: &str) -> Value {
    request["params"]["sessionId"] = json!(child);
    request
}

fn form(id: &str, child: &str) -> Value {
    addressed(serde_json::from_str(&question(json!(id))).unwrap(), child)
}

#[tokio::test]
async fn requests_are_fifo_across_owners_and_outlive_the_parent_turn() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut sub, prompt) = start_turn(&runtime).await;
    for id in ["a", "b"] {
        agent.update("s1", child(id, "running")).await;
    }
    agent.send(permission(json!("root"))).await;
    let first = until_pending(&mut sub).await;
    let mut second = addressed(permission(json!("kid")), "a");
    second["params"]["toolCall"]["title"] = json!("child action");
    agent.send(second).await;
    agent.send(form("question", "b")).await;
    agent.update("s1", child("a", "unknown")).await;
    sync(&mut agent, &mut sub, "ready").await;
    assert_eq!(sub.snapshot.pending.as_ref().unwrap().id, first.id);
    assert_eq!(sub.snapshot.pending.as_ref().unwrap().remaining, 2);
    assert!(sub.snapshot.assignments.iter().all(|r| r.waiting));
    assert_eq!(summary_of(&sub.snapshot, "t1"), "Run npm test");
    let feed = runtime
        .subscribe_child(&key, &work(&runtime, &key, "a"))
        .unwrap()
        .snapshot;
    assert_eq!(summary_of(&feed, "t1"), "child action");
    let second = feed.pending.unwrap();
    assert_eq!(
        runtime.answer(&key, &second.id, option("allow")),
        Ok(AnswerOutcome::NotPending { state: None })
    );
    runtime.answer(&key, &first.id, option("reject")).unwrap();
    assert_eq!(agent.recv().await["id"], "root");
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    follow(&mut sub, idle).await;
    let card = sub.snapshot.pending.as_ref().unwrap();
    assert_eq!(card.child.as_deref(), Some("a"));
    assert_eq!(card.id, second.id);
    assert_eq!(card.remaining, 1);
    let session = runtime.interactive_session(&key).unwrap();
    assert!(session.pending);
    let mut settled = session.latest.unwrap().settled;
    assert_eq!(
        *settled.wait_for(Option::is_some).await.unwrap(),
        Some(StopReason::EndTurn)
    );
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("later")]),
        Err(AgentRuntimeError::TurnActive)
    );
    runtime.answer(&key, &card.id, option("allow")).unwrap();
    assert_eq!(agent.recv().await["id"], "kid");
    assert_eq!(
        runtime.answer(&key, &card.id, option("allow")),
        Ok(AnswerOutcome::NotPending {
            state: Some(InteractionState::Answered)
        })
    );
    let card = runtime.subscribe(&key).unwrap().snapshot.pending.unwrap();
    assert_eq!(card.child.as_deref(), Some("b"));
    assert_eq!(card.remaining, 0);
    runtime
        .answer(&key, &card.id, InteractionAnswer::Decline)
        .unwrap();
    let reply = agent.recv().await;
    assert_eq!(reply["id"], "question");
    assert_eq!(reply["result"]["action"], "decline");
    sync(&mut agent, &mut sub, "done").await;
    assert!(sub.snapshot.pending.is_none());
    assert_eq!(sub.snapshot, runtime.subscribe(&key).unwrap().snapshot);
    agent.silent().await;
}

#[tokio::test]
async fn cancel_checks_current_assignment_grant_and_never_ends_other_work() {
    use crate::activity::ChildCancellation;
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut sub, _) = start_turn(&runtime).await;
    let mut start = child("a", "running");
    start["capabilities"] = json!({"cancel":{}});
    agent.update("s1", start.clone()).await;
    agent.update("a", child("b", "running")).await;
    agent.send(form("nested", "b")).await;
    agent.send(addressed(permission(json!("kid")), "a")).await;
    agent.send(permission(json!("root"))).await;
    sync(&mut agent, &mut sub, "ready").await;
    let work = sub.snapshot.assignments[0].id.clone();
    assert!(sub.snapshot.assignments[0].can_cancel);
    let mut revoke = start.clone();
    revoke["capabilities"] = json!({});
    agent.update("s1", revoke).await;
    sync(&mut agent, &mut sub, "revoked").await;
    assert!(!runtime.cancel_child(&key, "a", &work).unwrap());
    assert!(!runtime.cancel_child(&key, "b", &work).unwrap());
    agent.silent().await;
    agent.update("s1", start.clone()).await;
    sync(&mut agent, &mut sub, "granted").await;
    assert!(runtime.cancel_child(&key, "a", &work).unwrap());
    assert!(!runtime.cancel_child(&key, "a", &work).unwrap());
    let reply = agent.recv().await;
    assert_eq!(reply["id"], "kid");
    assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
    assert_eq!(
        agent.expect("session/cancel").await["params"]["sessionId"],
        "a"
    );
    sync(&mut agent, &mut sub, "requested").await;
    assert_eq!(
        sub.snapshot.assignments[0].cancellation,
        Some(ChildCancellation::Requested)
    );
    agent.update("s1", stopped("a", "end_turn")).await;
    agent.update("s1", start).await;
    agent.send(form("next", "a")).await;
    sync(&mut agent, &mut sub, "next").await;
    assert_eq!(
        sub.snapshot.assignments[0].state,
        DelegateState::Idle(Some(StopReason::EndTurn))
    );
    assert!(sub.snapshot.assignments[1].waiting);
    assert_eq!(sub.snapshot.pending.as_ref().unwrap().remaining, 2);
    assert!(!runtime.cancel_child(&key, "a", &work).unwrap());
    let next = sub.snapshot.assignments[2].id.clone();
    assert!(runtime.cancel_child(&key, "a", &next).unwrap());
    let reply = agent.recv().await;
    assert_eq!(reply["id"], "next");
    assert_eq!(reply["result"]["action"], "cancel");
    assert_eq!(
        agent.expect("session/cancel").await["params"]["sessionId"],
        "a"
    );
    agent.update("s1", child("a", "unknown")).await;
    sync(&mut agent, &mut sub, "uncertain").await;
    assert_eq!(
        sub.snapshot.assignments[2].cancellation,
        Some(ChildCancellation::Unconfirmed)
    );
    assert_eq!(
        sub.snapshot.pending.as_ref().unwrap().child.as_deref(),
        Some("b")
    );
    assert_eq!(sub.snapshot.pending.as_ref().unwrap().remaining, 1);
    agent.silent().await;
    drop(agent);
    follow(&mut sub, idle).await;
    assert!(sub.snapshot.pending.is_none());
    assert!(
        sub.snapshot
            .assignments
            .iter()
            .all(|r| !r.waiting && !r.can_cancel)
    );
}

#[tokio::test]
async fn detached_children_retain_the_host_but_not_the_receipt_or_git_turn() {
    let runtime = AgentRuntime::default();
    let turns = observed(&runtime);
    turns.release.add_permits(1);
    let (id, key, mut agent) = session(&runtime).await;
    let host = Arc::new(());
    let turn_lease = Arc::downgrade(&host);
    let background = Arc::new(());
    let weak = Arc::downgrade(&background);
    let claim = Mutex::new(Some(background));
    runtime.retain_background_work(move |_, _| {
        let hold: TurnHold = claim.lock().unwrap().take().unwrap();
        Some(hold)
    });
    let turn = runtime
        .prompt_holding(&key, &[PromptPart::text("delegate")], None, Some(host))
        .unwrap();
    let prompt = agent.expect("session/prompt").await;
    agent.update("s1", child("a", "running")).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    turns.until(2).await;
    turns.ending_hold.lock().unwrap().take();
    let mut receipt = runtime.interactive_session(&key).unwrap().latest.unwrap();
    assert_eq!(receipt.id, turn);
    assert_eq!(
        *receipt.settled.wait_for(Option::is_some).await.unwrap(),
        Some(StopReason::EndTurn)
    );
    assert_eq!(turn_lease.strong_count(), 0);
    assert!(runtime.subscribe_legacy(&key).is_err());
    assert!(runtime.connection(id).unwrap().needed());
    assert_eq!(weak.strong_count(), 1);
    assert_eq!(
        runtime.release_session(&key).await,
        Err(AgentRuntimeError::TurnActive)
    );
    turns.release.add_permits(1);
    let next = runtime
        .prompt(&key, &[PromptPart::text("continue")])
        .unwrap();
    let next_prompt = agent.expect("session/prompt").await;
    agent
        .reply(&next_prompt, json!({"stopReason":"end_turn"}))
        .await;
    turns.until(4).await;
    let mut second = runtime.interactive_session(&key).unwrap().latest.unwrap();
    assert_eq!(second.id, next);
    assert_ne!(second.id, receipt.id);
    assert_eq!(
        *second.settled.wait_for(Option::is_some).await.unwrap(),
        Some(StopReason::EndTurn)
    );
    assert_eq!(weak.strong_count(), 1);
    agent.send(addressed(permission(json!("late")), "a")).await;
    agent.update("s1", child("a", "unknown")).await;
    let mut sub = runtime.subscribe(&key).unwrap();
    sync(&mut agent, &mut sub, "request").await;
    let card = sub.snapshot.pending.unwrap();
    drop(sub.deltas);
    assert_eq!(card.child.as_deref(), Some("a"));
    assert_eq!(
        runtime.release_session(&key).await,
        Err(AgentRuntimeError::TurnActive)
    );
    assert!(runtime.connection(id).unwrap().needed());
    assert_eq!(weak.strong_count(), 1);
    runtime.answer(&key, &card.id, option("reject")).unwrap();
    assert_eq!(agent.recv().await["id"], "late");
    assert_eq!(weak.strong_count(), 0);
    assert!(!runtime.connection(id).unwrap().needed());
    assert_eq!(
        turns.events(),
        [
            ("began".into(), None),
            ("ended".into(), None),
            ("began".into(), None),
            ("ended".into(), None)
        ]
    );
    assert!(!receipt.settled.has_changed().unwrap_or(false));
    agent.silent().await;
    runtime.release_session(&key).await.unwrap();
}

#[tokio::test]
async fn session_file_observation_is_scoped_to_the_selected_child() {
    let runtime = AgentRuntime::default();
    let (key, mut agent, mut sub, _prompt) = start_turn(&runtime).await;
    for id in ["a", "b"] {
        agent.update("s1", child(id, "running")).await;
        agent.update(id,json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"Read","locations":[{"path":format!("/{id}.pdf")}]})).await;
    }
    sync(&mut agent, &mut sub, "ready").await;
    let proof = |assignment: Option<String>| {
        runtime.observe_session_file(
            &key,
            crate::session_files::ItemFile {
                assignment,
                item_id: "t".into(),
                selector: crate::session_files::FileSelector::ToolLocation {
                    path: "/a.pdf".into(),
                },
            },
        )
    };
    let issued = proof(Some(work(&runtime, &key, "a"))).unwrap();
    assert!(issued.current());
    assert!(proof(None).is_none());
    assert!(proof(Some(work(&runtime, &key, "b"))).is_none());
    agent
        .update(
            "a",
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","locations":[]}),
        )
        .await;
    sync(&mut agent, &mut sub, "changed").await;
    assert!(!issued.current());
}
