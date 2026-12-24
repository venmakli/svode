//! Streamed text items: each change of an item's detail reaches consumers
//! as a delta of that item (DF-195 R3), so a shown item can follow its
//! detail after its summary stops growing.

use serde_json::json;

use super::*;
use crate::identity::IdentityNamespace;

fn live_projection() -> Projection {
    Projection::new(
        SessionKey {
            agent: "claude-code".into(),
            namespace: IdentityNamespace::Acp,
            session_id: "s1".into(),
        },
        PathBuf::from("/project"),
        ConnectionState::Ready,
        Projection::live_history(),
        false,
        WriterState::None,
        Retention::default(),
        Arc::new(AtomicUsize::new(0)),
    )
}

#[test]
fn every_chunk_of_a_long_message_or_reasoning_sends_an_item_delta_and_the_detail_holds_the_whole_text()
 {
    let chunk = "word ".repeat(200);
    for update in ["agent_message_chunk", "agent_thought_chunk"] {
        let mut projection = live_projection();
        let mut deltas = projection.subscribe().deltas;
        let mut whole = String::new();
        let mut summaries = Vec::new();
        // Ten chunks of 1000 bytes: the text passes the 4 KB summary.
        for _ in 0..10 {
            let (_, normalized) = normalize::session_update(
                json!({
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": update,
                        "content": { "type": "text", "text": chunk },
                    },
                }),
                AgentAdapterKind::from_id("claude-code"),
            )
            .unwrap();
            projection.apply(normalized);
            whole.push_str(&chunk);

            let delta = deltas.try_recv().expect("a delta for the chunk");
            let Change::Item(item) = delta.change else {
                panic!("{update}: not an item delta: {:?}", delta.change);
            };
            assert!(deltas.try_recv().is_err(), "{update}: one delta per chunk");
            assert_eq!(item.has_detail, whole.len() > SUMMARY_LIMIT, "{update}");
            assert_eq!(
                projection.detail(&item.id),
                DetailOutcome::Available {
                    blocks: vec![DetailBlock::Text {
                        text: whole.clone(),
                    }],
                },
                "{update}"
            );
            summaries.push(item.summary);
        }
        // Past the bound the summary stays: only the delta tells of the change.
        let bounded = &summaries[4..];
        assert!(
            bounded.iter().all(|summary| summary == &bounded[0]),
            "{update}"
        );
    }
}

#[test]
fn message_timestamp_survives_deltas_and_resubscription_without_stamping_older_data() {
    let mut projection = live_projection();
    projection.snapshot.session.agent = "grok-build".into();
    let mut subscription = projection.subscribe();
    let mut received = subscription.snapshot;
    for (timestamp, expected) in [(0, None), (43, Some(43)), (42, Some(43)), (99, Some(43))] {
        let (_, chunk) = normalize::session_update(json!({
            "sessionId":"s1",
            "_meta":{"agentTimestampMs":timestamp},
            "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"a"}}
        }), Some(AgentAdapterKind::GrokBuild)).unwrap();
        projection.apply(chunk);
        let wire = serde_json::to_value(subscription.deltas.try_recv().unwrap()).unwrap();
        assert_eq!(
            wire["value"].get("messageTimestampMs"),
            expected.map(|n| json!(n)).as_ref()
        );
        assert!(wire["value"].get("_meta").is_none());
        assert!(received.apply(&serde_json::from_value(wire).unwrap()));
        let snapshot = projection.subscribe().snapshot;
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            wire["items"][0].get("messageTimestampMs"),
            expected.map(|n| json!(n)).as_ref()
        );
        assert_eq!(
            received,
            serde_json::from_value::<SessionSnapshot>(wire).unwrap()
        );
        assert_eq!(received.items.len(), 1);
        assert_eq!(received.items[0].message_timestamp_ms, expected);
    }
}

#[test]
fn message_timestamp_ignores_invalid_metadata_other_adapters_and_non_messages() {
    let mut projection = live_projection();
    let mut send = |agent, kind, outer, inner| {
        let (_, normalized) = normalize::session_update(
            json!({
                "sessionId":"s1", "_meta":outer,
                "update":{"sessionUpdate":kind,"_meta":inner, "toolCallId":"tool",
                    "content":{"type":"text","text":"kept"}}
            }),
            agent,
        )
        .unwrap();
        projection.apply(normalized);
        projection.snapshot.items.last().unwrap().clone()
    };
    let grok = Some(AgentAdapterKind::GrokBuild);
    let qwen = Some(AgentAdapterKind::QwenCode);
    let message = "agent_message_chunk";
    let outer = json!({"agentTimestampMs":1});
    let inner = json!({"timestamp":253402300799999_u64});
    for agent in [
        None,
        Some(AgentAdapterKind::Codex),
        Some(AgentAdapterKind::ClaudeCode),
    ] {
        assert_eq!(
            send(agent, message, outer.clone(), inner.clone()).message_timestamp_ms,
            None
        );
    }
    for value in [
        json!(null),
        json!("1"),
        json!(-1),
        json!(0),
        json!(true),
        json!(1.5),
        json!(253402300800000_u64),
        json!(u64::MAX),
    ] {
        for item in [
            send(
                grok,
                message,
                json!({"agentTimestampMs":value}),
                inner.clone(),
            ),
            send(qwen, message, outer.clone(), json!({"timestamp":value})),
        ] {
            assert!(matches!(item.kind, ItemKind::AgentMessage { .. }));
            assert!(item.summary.ends_with("kept"));
            assert_eq!(item.message_timestamp_ms, None);
        }
    }
    assert_eq!(
        send(grok, message, json!([]), inner.clone()).message_timestamp_ms,
        None
    );
    assert_eq!(
        send(qwen, message, outer.clone(), json!("bad")).message_timestamp_ms,
        None
    );
    assert_eq!(
        send(grok, message, outer.clone(), inner.clone()).message_timestamp_ms,
        Some(1)
    );
    assert_eq!(
        send(qwen, "user_message_chunk", outer.clone(), inner.clone()).message_timestamp_ms,
        Some(253402300799999)
    );
    let thought = send(grok, "agent_thought_chunk", outer.clone(), inner.clone());
    assert!(matches!(thought.kind, ItemKind::Reasoning));
    assert_eq!(thought.message_timestamp_ms, None);
    let (_, tool) = normalize::session_update(json!({
        "sessionId":"s1","_meta":outer,"update":{"sessionUpdate":"tool_call","toolCallId":"tool","_meta":inner}
    }),grok).unwrap();
    projection.apply(tool);
    let tool = projection.snapshot.items.last().unwrap();
    assert!(matches!(tool.kind, ItemKind::ToolCall { .. }));
    assert_eq!(tool.message_timestamp_ms, None);
}

#[test]
fn prompt_suggestions_accept_only_whole_bounded_options_and_never_replay() {
    let mut projection = live_projection();
    projection.retention.item_detail = 8;
    let options = || {
        normalize::session_update(json!({
        "sessionId":"s1",
        "update":{"sessionUpdate":"prompt_suggestions_update", "suggestions":[
            null,
            {"prompt":[{"type":"text","text":true}]},
            {"prompt":[{"type":"text","text":"A"},{"type":"resource_link","uri":"file:///tmp/a"}]},
            {"prompt":[{"type":"image","data":"AA=="}]},
            {"prompt":[{"type":"other","text":"unknown"}]},
            {"prompt":[{"type":"text","text":" \n "}]},
            {"prompt":[{"type":"text","text":"12345"},{"type":"text","text":"6789"}]},
            {"prompt":[{"type":"text","text":" ab "},{"type":"text","text":"c\nd "}]},
            {"prompt":[{"type":"text","text":"later"}]}
        ]}
    }),None).unwrap().1
    };
    projection.replay = Some(Replay::default());
    projection.apply(options());
    projection.end_replay();
    projection.apply(options());
    assert_eq!(projection.snapshot.seq, 0);
    for reason in [
        StopReason::Error,
        StopReason::Cancelled,
        StopReason::Interrupted,
        StopReason::Refusal,
        StopReason::MaxTokens,
        StopReason::EndTurn,
    ] {
        let turn = format!("{reason:?}");
        projection.begin_turn(&turn, "input", vec![]).unwrap();
        projection.apply(options());
        assert_eq!(projection.snapshot.prompt_suggestion, None);
        projection.finish_turn(&turn, reason, None);
        if reason != StopReason::EndTurn {
            projection.apply(options());
            assert_eq!(projection.snapshot.prompt_suggestion, None);
        }
    }
    assert_eq!(
        projection.snapshot.prompt_suggestion.as_deref(),
        Some(" ab c\nd ")
    );
    let mut snapshot = projection.subscribe().snapshot;
    let mut changes = projection.subscribe().deltas;
    projection.apply(normalize::session_update(json!({"sessionId":"s1","update":{"sessionUpdate":"prompt_suggestions_update","suggestions":[{"prompt":[]}]}}),None).unwrap().1);
    let delta = serde_json::to_value(changes.try_recv().unwrap()).unwrap();
    assert_eq!(delta["change"], "prompt_suggestion");
    assert_eq!(delta["value"], serde_json::Value::Null);
    assert!(snapshot.apply(&serde_json::from_value(delta).unwrap()));
    assert_eq!(snapshot, projection.snapshot);
    let old = serde_json::to_value(&snapshot).unwrap();
    assert!(old.get("promptSuggestion").is_none());
    assert_eq!(
        serde_json::from_value::<SessionSnapshot>(old).unwrap(),
        snapshot
    );
    projection.apply(options());
    assert!(projection.snapshot.prompt_suggestion.is_some());
    projection.set_connection(ConnectionState::Degraded);
    projection.set_connection(ConnectionState::Ready);
    projection.apply(options());
    assert_eq!(projection.snapshot.prompt_suggestion, None);
    projection.begin_turn("last", "input", vec![]).unwrap();
    projection.apply(options());
    projection.finish_turn("last", StopReason::EndTurn, None);
    projection.interrupt();
    projection.apply(options());
    assert_eq!(projection.snapshot.prompt_suggestion, None);
}
