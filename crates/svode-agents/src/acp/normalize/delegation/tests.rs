use super::super::{FailureSeverity, prompt_outcome};
use super::*;
use crate::acp::initialize_request;
use serde_json::json;

fn event(update: Value) -> Event {
    let (owner, event) = decode(
        json!({"sessionId":"parent","update":update}),
        Some(AgentAdapterKind::Codex),
    )
    .unwrap();
    assert_eq!(owner, "parent");
    event
}

fn child(update: Value) -> Child {
    let Event::Child(child) = event(update) else {
        panic!()
    };
    assert_eq!(child.id, "kid");
    child
}

#[test]
fn standard_patches_replace_whole_snapshots_and_distinguish_null_from_omission() {
    let first = child(
        json!({"sessionUpdate":"subagent_update","sessionId":"kid","title":"A","description":"check","capabilities":{"cancel":{}},"state":{"state":"running"}}),
    );
    assert!(first.can_announce);
    assert_eq!(first.title, Patch::Set("A".into()));
    assert_eq!(first.description, Patch::Set("check".into()));
    assert_eq!(first.cancel, Some(true));
    assert_eq!(first.state, Patch::Set(State::Running));
    let patch = child(json!({"sessionUpdate":"subagent_update","sessionId":"kid","title":null}));
    assert_eq!(patch.title, Patch::Clear);
    assert_eq!(patch.description, Patch::Keep);
    assert_eq!(patch.cancel, None);
    assert_eq!(patch.state, Patch::Keep);
    for caps in [json!({}), json!({"cancel":null}), Value::Null] {
        let reset = child(
            json!({"sessionUpdate":"subagent_update","sessionId":"kid","capabilities":caps,"state":null}),
        );
        assert_eq!(reset.state, Patch::Clear);
        assert_eq!(reset.cancel, Some(false));
    }
    for (snapshot, expected) in [
        (json!({"state":"requires_action"}), State::RequiresAction),
        (json!({"state":"unknown"}), State::Unknown),
        (json!({"state":"future"}), State::Unknown),
        (
            json!({"state":"idle","stopReason":"max_tokens"}),
            State::Idle(Some(StopReason::MaxTokens)),
        ),
        (
            json!({"state":"idle","stopReason":"error"}),
            State::Idle(Some(StopReason::Error)),
        ),
        (json!({"state":"idle"}), State::Idle(None)),
    ] {
        assert_eq!(
            child(json!({"sessionUpdate":"subagent_update","sessionId":"kid","state":snapshot}))
                .state,
            Patch::Set(expected)
        );
    }
}

#[test]
fn air_only_spawn_announces_work() {
    let spawn = child(
        json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"kid","name":"A","task":"check","capabilities":{}}),
    );
    assert!(spawn.can_announce);
    assert_eq!(spawn.title, Patch::Set("A".into()));
    assert_eq!(spawn.description, Patch::Set("check".into()));
    assert_eq!(spawn.cancel, Some(false));
    assert_eq!(spawn.state, Patch::Set(State::Running));
    for (value, state) in [
        ("completed", State::Idle(Some(StopReason::EndTurn))),
        ("cancelled", State::Idle(Some(StopReason::Cancelled))),
        ("failed", State::Idle(Some(StopReason::Error))),
        ("disconnected", State::Disconnected),
    ] {
        let end = child(
            json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"kid","state":value}),
        );
        assert!(!end.can_announce);
        assert_eq!(end.state, Patch::Set(state));
    }
}

#[test]
fn directed_message_replaces_ordered_blocks_or_appends_one_to_the_outer_message() {
    let msg = event(
        json!({"sessionUpdate":"session_message","messageId":"m","senderSessionId":"parent","recipientSessionId":"kid","content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]}),
    );
    let Event::Message {
        id,
        sender,
        recipient,
        content: Patch::Set(blocks),
        ..
    } = msg
    else {
        panic!()
    };
    assert_eq!(id, "m");
    assert_eq!(sender, Patch::Set("parent".into()));
    assert_eq!(recipient, Patch::Set("kid".into()));
    assert_eq!(
        blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(
        matches!(event(json!({"sessionUpdate":"session_message","messageId":"m","senderMessageId":null,"recipientMessageId":"r"})),Event::Message{content:Patch::Keep,sender_message:Patch::Clear, recipient_message:Patch::Set(r),..} if r=="r")
    );
    assert!(
        matches!(event(json!({"sessionUpdate":"session_message","messageId":"m","content":[]})),Event::Message{content:Patch::Set(v),..} if v.is_empty())
    );
    assert!(
        matches!(event(json!({"sessionUpdate":"session_message_chunk","messageId":"m","content":{"type":"text","text":"three"}})),Event::Append{id,content} if id=="m"&&content.text=="three")
    );
}

#[test]
fn only_explicit_session_links_replace_links_without_losing_tool_output() {
    let linked = event(
        json!({"sessionUpdate":"tool_call","toolCallId":"t","content":[{"type":"session","sessionId":"a"},{"type":"content","content":{"type":"text","text":"result"}},{"type":"session","sessionId":"b"}]}),
    );
    let Event::Activity {
        change: Normalized::Tool(tool),
        links: Some(links),
        tool_start: true,
    } = linked
    else {
        panic!()
    };
    assert_eq!(links, ["a", "b"]);
    assert_eq!(tool.blocks.unwrap().len(), 1);
    for kind in ["tool_call", "tool_call_update"] {
        assert!(matches!(
            event(
                json!({"sessionUpdate":kind,"toolCallId":"t","title":"spawnAgent","rawInput":{"sessionId":"fake"}})
            ),
            Event::Activity {
                change: Normalized::Tool(_),
                links: None,
                ..
            }
        ));
    }
    assert!(
        matches!(event(json!({"sessionUpdate":"tool_call_update","toolCallId":"t","content":[]})),Event::Activity{links:Some(v),..} if v.is_empty())
    );
    assert!(matches!(
        event(json!({"sessionUpdate":"future","sessionId":"kid"})),
        Event::Activity {
            change: Normalized::Generic(_),
            links: None,
            ..
        }
    ));
}

// Captured from codex-acp 2.17.0 with a scripted CODEX_PATH app-server.
// Each case started a fresh session/new (no MCP servers) and session/prompt
// ("test"), plus session/cancel for cancel. Omit setup and commands updates.
#[test]
fn codex_matrix_preserves_failures_only_with_air_and_selects_the_expected_protocol() {
    let mut count = 0;
    for line in include_str!("../../../../tests/fixtures/df419/codex-acp-2.17.0.jsonl").lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let mode = row["mode"].as_str().unwrap();
        let air = mode != "std";
        if let Some(request) = row.get("initialize") {
            let mut future = initialize_request(air, true);
            assert!(future["clientCapabilities"].get("subagents").is_none());
            if mode != "old" {
                future["clientCapabilities"]["subagents"] = json!({});
            }
            assert_eq!(future, *request);
            assert!(
                initialize_request(air, false)["clientCapabilities"]
                    .get("subagents")
                    .is_none()
            );
            continue;
        }
        count += 1;
        let mut children = vec![];
        let mut messages = vec![];
        let mut warnings = 0;
        let mut directed = 0;
        for params in row["updates"].as_array().unwrap() {
            let (owner, event) = decode(params.clone(), Some(AgentAdapterKind::Codex)).unwrap();
            assert_eq!(owner, "root");
            match event {
                Event::Child(c) => children.push(c),
                Event::Message { .. } => directed += 1,
                Event::Activity {
                    change: Normalized::Message { text, .. },
                    ..
                } => messages.push(text),
                Event::Activity {
                    change:
                        Normalized::SessionInfo {
                            failure: Some(f), ..
                        },
                    ..
                } => {
                    assert_eq!(f.severity, FailureSeverity::Warning);
                    warnings += 1;
                }
                _ => {}
            }
        }
        let scenario = row["scenario"].as_str().unwrap();
        assert_eq!(warnings, usize::from(air && scenario == "retry"));
        if scenario == "spawn" {
            match mode {
                "old" => assert!(children.is_empty()),
                "air" => {
                    assert_eq!(children.len(), 2);
                    assert_eq!(children[0].id, "child");
                    assert_eq!(children[0].state, Patch::Set(State::Running));
                }
                "std" => {
                    assert_eq!(children[0].id, "root:subagent:child");
                    assert_eq!(directed, 2);
                }
                _ => panic!(),
            }
            if mode != "old" {
                assert_eq!(
                    children.last().unwrap().state,
                    Patch::Set(State::Idle(Some(StopReason::EndTurn)))
                );
            }
        }
        match scenario {
            "limit" | "error" if !air => {
                assert_eq!(messages, ["fixture failure\n\n"]);
                assert_eq!(
                    row["error"]["code"],
                    if scenario == "limit" { -32003 } else { -32603 }
                );
            }
            "limit" => {
                assert!(messages.is_empty());
                assert_eq!(row["error"]["code"], -32003);
                assert_eq!(
                    row["error"]["data"]["_meta"]["jetbrains"]["air"]["sessionFailure"]["category"],
                    "limit"
                );
            }
            "error" => {
                assert!(messages.is_empty());
                let (reason, failure) = prompt_outcome(row["result"].clone()).unwrap();
                assert_eq!(reason, StopReason::Error);
                assert_eq!(failure.unwrap().text, "fixture failure");
            }
            "cancel" => {
                assert!(messages.is_empty());
                assert_eq!(
                    prompt_outcome(row["result"].clone()).unwrap(),
                    (StopReason::Cancelled, None)
                );
            }
            "ok" | "retry" | "spawn" => {
                assert_eq!(messages, ["ok"]);
                assert_eq!(
                    prompt_outcome(row["result"].clone()).unwrap(),
                    (StopReason::EndTurn, None)
                );
            }
            _ => panic!(),
        }
    }
    assert_eq!(count, 18);
}
