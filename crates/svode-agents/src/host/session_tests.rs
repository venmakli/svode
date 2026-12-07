use std::time::Duration;

use crate::activity::{
    Change, ConnectionState, HistorySource, HistoryState, InteractionState, PendingInteraction,
    SessionDelta, SessionSnapshot, TurnPhase, TurnState, WriterState,
};
use crate::identity::{IdentityNamespace, SessionKey};
use crate::status::{InteractionKind, SessionState, SessionStatus};
use tokio::sync::{broadcast, mpsc};

use super::*;

fn host(path: &Path) -> AgentSessionHost {
    AgentSessionHost::for_installation(
        path,
        AgentSetupHost::new(path, path.to_path_buf()),
        Handle::current(),
    )
}

fn key() -> SessionKey {
    SessionKey {
        agent: "scripted".into(),
        namespace: IdentityNamespace::Acp,
        session_id: "s1".into(),
    }
}

fn snapshot(seq: u64) -> SessionSnapshot {
    SessionSnapshot {
        seq,
        session: key(),
        connection: ConnectionState::Ready,
        turn: TurnState {
            turn_id: None,
            phase: TurnPhase::None,
            last_outcome: None,
            status: SessionStatus::runtime(SessionState::Idle { stop_reason: None }),
        },
        items: Vec::new(),
        pending: None,
        history: HistoryState {
            source: HistorySource::Live,
            available: true,
            truncated_items: None,
            truncated_turns: None,
        },
        writer: WriterState::Acp,
        settings: Vec::new(),
        commands: Vec::new(),
        usage: None,
        title: None,
    }
}

fn delta(seq: u64) -> SessionDelta {
    SessionDelta {
        seq,
        change: Change::Connection(ConnectionState::Ready),
    }
}

fn permission(state: InteractionState) -> PendingInteraction {
    PendingInteraction {
        id: "interaction:1".into(),
        kind: InteractionKind::Permission,
        title: "touch probe.txt".into(),
        tool_call_id: Some("call_1".into()),
        options: Vec::new(),
        fields: Vec::new(),
        state,
    }
}

/// A delivery into a test sink; the sink stays open while `receiver` lives.
fn deliver(
    state: &AgentSessionHost,
    client: AgentClientId,
    snapshot: SessionSnapshot,
    deltas: broadcast::Receiver<SessionDelta>,
) -> (u64, mpsc::UnboundedReceiver<ActivityMessage>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let id = state.deliver(
        client,
        SessionSubscription { snapshot, deltas },
        move |message| sender.send(message).is_ok(),
    );
    (id.unwrap(), receiver)
}

async fn next(receiver: &mut mpsc::UnboundedReceiver<ActivityMessage>) -> ActivityMessage {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("a message is delivered")
        .expect("the delivery is open")
}

async fn closed(receiver: &mut mpsc::UnboundedReceiver<ActivityMessage>) {
    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("the delivery ends");
    assert!(message.is_none(), "unexpected message {message:?}");
}

async fn wait_for_count(state: &AgentSessionHost, count: usize) {
    for _ in 0..500 {
        if state.subscription_count() == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected {count} subscriptions");
}

#[tokio::test]
async fn the_snapshot_comes_first_then_the_deltas_after_it_in_order() {
    let directory = tempfile::tempdir().unwrap();
    let state = host(directory.path());
    let client = state.open_client();
    let (sender, deltas) = broadcast::channel(16);
    let (_, mut receiver) = deliver(&state, client, snapshot(4), deltas);

    let ActivityMessage::Snapshot(mut local) = next(&mut receiver).await else {
        panic!("the first message is the snapshot");
    };
    sender.send(delta(5)).unwrap();
    sender
        .send(SessionDelta {
            seq: 6,
            change: Change::Pending(permission(InteractionState::Pending)),
        })
        .unwrap();
    sender
        .send(SessionDelta {
            seq: 7,
            change: Change::Pending(permission(InteractionState::Answered)),
        })
        .unwrap();
    for seq in 5..=7 {
        let ActivityMessage::Delta(delta) = next(&mut receiver).await else {
            panic!("deltas follow the snapshot");
        };
        assert_eq!(delta.seq, seq);
        assert!(local.apply(&delta));
    }
    assert_eq!(local.seq, 7);
    assert_eq!(local.pending, None, "an answered request is not pending");
}

#[tokio::test]
async fn a_lagging_delivery_shows_the_consumer_a_seq_gap() {
    let directory = tempfile::tempdir().unwrap();
    let state = host(directory.path());
    let client = state.open_client();
    let (sender, deltas) = broadcast::channel(2);
    for seq in 1..=5 {
        sender.send(delta(seq)).unwrap();
    }
    let (_, mut receiver) = deliver(&state, client, snapshot(0), deltas);

    let ActivityMessage::Snapshot(mut local) = next(&mut receiver).await else {
        panic!("the first message is the snapshot");
    };
    let ActivityMessage::Delta(delta) = next(&mut receiver).await else {
        panic!("a delta follows");
    };
    assert!(delta.seq > local.seq + 1);
    assert!(!local.apply(&delta), "the consumer resubscribes on the gap");
}

#[tokio::test]
async fn detaching_a_client_drops_only_its_own_deliveries() {
    let directory = tempfile::tempdir().unwrap();
    let state = host(directory.path());
    let client = state.open_client();
    let (sender, _) = broadcast::channel(16);
    let (_, mut reloaded) = deliver(&state, client, snapshot(0), sender.subscribe());
    let (_, mut other) = deliver(&state, state.open_client(), snapshot(0), sender.subscribe());
    next(&mut reloaded).await;
    next(&mut other).await;

    state.release_client(client);
    assert_eq!(state.subscription_count(), 1);
    closed(&mut reloaded).await;
    sender.send(delta(1)).unwrap();
    assert!(matches!(next(&mut other).await, ActivityMessage::Delta(_)));
}

#[tokio::test]
async fn unsubscribe_and_a_failed_send_end_the_delivery() {
    let directory = tempfile::tempdir().unwrap();
    let state = host(directory.path());
    let client = state.open_client();
    let (sender, _) = broadcast::channel(16);
    let (id, mut receiver) = deliver(&state, client, snapshot(0), sender.subscribe());
    next(&mut receiver).await;
    let other = state.open_client();
    state.unsubscribe(other, id);
    assert_eq!(state.subscription_count(), 1);
    state.unsubscribe(client, id);
    closed(&mut receiver).await;
    state.unsubscribe(client, id);

    state
        .deliver(
            client,
            SessionSubscription {
                snapshot: snapshot(0),
                deltas: sender.subscribe(),
            },
            |_| false,
        )
        .unwrap();
    wait_for_count(&state, 0).await;
    assert_eq!(
        sender.receiver_count(),
        0,
        "no delivery keeps the session subscribed"
    );
}

#[tokio::test]
async fn subscribing_to_an_unknown_session_is_a_typed_error() {
    let directory = tempfile::tempdir().unwrap();
    let state = host(directory.path());
    let client = state.open_client();
    let error = state.subscribe(client, &key(), |_| true).unwrap_err();
    assert_eq!(error, AgentRuntimeError::SessionNotFound);
    assert_eq!(state.subscription_count(), 0);
}

#[cfg(unix)]
mod first_prompt_producer {
    use super::*;
    use crate::drafts::DraftSession as DraftKind;
    use crate::prompt::PromptAdmission;
    use crate::turns::{TurnBoundary, TurnFuture, TurnObserver};
    use std::collections::BTreeMap;
    use svode_core::runtime::session_origin::{SessionOrigin, SessionOriginStore};

    struct Planner(AcpLaunch);

    impl LaunchPlanner for Planner {
        fn catalog_agents(&self) -> Vec<String> {
            Vec::new()
        }
        fn plan<'a>(&'a self, agent: &'a str) -> PlanFuture<'a> {
            Box::pin(async move {
                if agent == self.0.agent {
                    Ok(self.0.clone())
                } else {
                    Err(LaunchUnavailable::NotSupported)
                }
            })
        }
        fn plan_draft(&self, _: CustomAgentDefinition) -> PlanFuture<'_> {
            Box::pin(async { Err(LaunchUnavailable::NotSupported) })
        }
        fn declarations(&self) -> Vec<(String, AgentInfo)> {
            Vec::new()
        }
        fn keep_declared<'a>(&'a self, _: &'a AcpLaunch, _: &'a AgentInfo) -> KeepFuture<'a> {
            Box::pin(async {})
        }
    }

    #[derive(Default)]
    struct Effects {
        receipts: Mutex<Vec<SessionTurnWitness>>,
        custody: Mutex<Vec<(SessionKey, String)>>,
        began: Mutex<Vec<TurnBoundary>>,
        ended: Mutex<Vec<(TurnBoundary, bool)>>,
    }

    impl TurnObserver for Effects {
        fn began(
            &self,
            turn: &TurnBoundary,
            _: Option<svode_core::git::version_context::VersionWork>,
        ) -> TurnFuture {
            // The same owner emits the receipt before the existing Git
            // boundary can prepare and before the provider receives a call.
            if self.began.lock().unwrap().is_empty() {
                assert_eq!(self.receipts.lock().unwrap()[0].turn_id(), turn.turn_id);
            }
            self.began.lock().unwrap().push(turn.clone());
            Box::pin(async {})
        }

        fn ended(&self, _: &TurnBoundary) {
            unreachable!("the usual observer receives ended_holding")
        }

        fn ended_holding(&self, turn: &TurnBoundary, hold: Option<TurnHold>) {
            self.ended
                .lock()
                .unwrap()
                .push((turn.clone(), hold.is_some()));
        }
    }

    impl PromptAdmission for Effects {
        fn claim(&self, session: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
            self.custody
                .lock()
                .unwrap()
                .push((session.clone(), turn.into()));
            Ok(())
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        cwd: PathBuf,
        log: PathBuf,
        gate: PathBuf,
        host: Arc<AgentSessionHost>,
        effects: Arc<Effects>,
        origins: SessionOriginStore,
    }

    impl Fixture {
        fn new(kind: DraftKind) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let cwd = temp.path().join("project");
            std::fs::create_dir(&cwd).unwrap();
            let log = temp.path().join("calls");
            let gate = temp.path().join("reply");
            let runtime = AgentRuntime::new(crate::RuntimeConfig {
                request_timeout: Duration::from_secs(3),
                ..Default::default()
            });
            let effects = Arc::new(Effects::default());
            runtime.observe_turns(effects.clone());
            // Actual isolated native ACP process. IDs are distinct on the
            // next launch as well; replies pause only after prompt delivery.
            const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  method=${line#*'"method":"'}; method=${method%%'"'*}
  printf '%s\n' "$method" >> "$SVODE_CALLS"
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"close":{},"delete":{}}},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/new"'*) n=$(grep -c '^session/new$' "$SVODE_CALLS")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s%s","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"old","options":[{"value":"old","name":"Old"},{"value":"next","name":"Next"}]}]}}\n' "$id" "$n";;
    *'"method":"session/set_config_option"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"next","options":[{"value":"old","name":"Old"},{"value":"next","name":"Next"}]}]}}\n' "$id";;
    *'"method":"session/prompt"'*) n=$(grep -c '^session/prompt$' "$SVODE_CALLS")
      while [ ! -f "$SVODE_GATE.$n" ]; do sleep 0.01; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
    *'"method":"session/close"'*|*'"method":"session/delete"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
            let launch = AcpLaunch {
                agent: "scripted".into(),
                program: "/bin/sh".into(),
                args: vec!["-c".into(), SCRIPT.into()],
                environment: None,
                env: BTreeMap::from([
                    ("SVODE_CALLS".into(), log.to_string_lossy().into_owned()),
                    ("SVODE_GATE".into(), gate.to_string_lossy().into_owned()),
                ]),
                cwd: cwd.clone(),
                acp_id_is_native: false,
                lists_catalog: false,
                read_only_open: false,
                reads_during_external_turn: false,
                writer_refusal: None,
                session_per_connection: false,
                keeps_loaded_sessions: false,
                draft_session: kind,
            };
            let host = Arc::new(AgentSessionHost::new(
                runtime,
                Planner(launch),
                Handle::current(),
            ));
            let origins = SessionOriginStore::new(
                temp.path(),
                "a0000000-0000-0000-0000-000000000001".parse().unwrap(),
                "b0000000-0000-0000-0000-000000000001".parse().unwrap(),
            );
            Self {
                _temp: temp,
                cwd,
                log,
                gate,
                host,
                effects,
                origins,
            }
        }

        fn runtime(&self) -> &AgentRuntime {
            self.host.runtime()
        }

        fn observer(&self) -> Arc<dyn FirstPromptObserver> {
            let effects = self.effects.clone();
            Arc::new(move |receipt: SessionTurnWitness| {
                // Only ephemeral local evidence in the actual prompt lock.
                effects.receipts.lock().unwrap().push(receipt);
            })
        }

        fn origin(&self) -> SessionOrigin {
            SessionOrigin {
                project_id: "project".into(),
                space_id: Some("child".into()),
            }
        }

        fn pending_origin(&self) -> PendingSessionOrigin {
            self.origins.begin(self.origin()).unwrap()
        }

        async fn draft(&self, client: AgentClientId) -> (u64, SessionKey) {
            let draft = self.host.hold_draft(client, "scripted", &self.cwd).await;
            (draft.hold.unwrap(), draft.session.unwrap())
        }

        async fn start(
            &self,
            client: AgentClientId,
            hold: Option<u64>,
            admission: Option<Arc<dyn PromptAdmission>>,
        ) -> Result<SessionStart, AgentRuntimeError> {
            self.host
                .start_session_observed(
                    client,
                    "scripted",
                    &self.cwd,
                    &[SettingValue {
                        setting: "model".into(),
                        value: "next".into(),
                    }],
                    &[PromptPart::text("First")],
                    hold,
                    Some(TurnMark::AgentCommits),
                    Some(self.pending_origin()),
                    Some(Arc::new(())),
                    admission,
                    self.observer(),
                )
                .await
        }

        fn calls(&self, method: &str) -> usize {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == method)
                .count()
        }

        async fn until(&self, condition: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        async fn terminal(&self, session: &SessionKey, n: usize) {
            std::fs::write(format!("{}.{n}", self.gate.display()), b"").unwrap();
            self.until(|| {
                self.runtime()
                    .watch(session)
                    .is_ok_and(|sub| sub.snapshot.turn.phase == TurnPhase::None)
                    && self.effects.ended.lock().unwrap().len() == n
            })
            .await;
        }

        fn accepted(&self, start: SessionStart, index: usize) -> SessionKey {
            let SessionStart::Started { session, turn_id } = start else {
                panic!("not started")
            };
            let receipts = self.effects.receipts.lock().unwrap();
            assert_eq!(receipts.len(), index + 1);
            let receipt = &receipts[index];
            assert_eq!(receipt.session(), &session);
            assert_eq!(receipt.turn_id(), turn_id);
            assert_eq!(receipt.workdir(), &self.cwd);
            assert!(self.runtime().is_current_session_turn(receipt));
            assert_eq!(
                self.origins.lookup(&session.origin_storage_key()).unwrap(),
                Some(self.origin())
            );
            assert_eq!(
                self.runtime().watch(&session).unwrap().snapshot.settings[0].current_value,
                "next"
            );
            session
        }
    }

    #[tokio::test]
    async fn prepared_first_prompt_native_fresh_and_selected_draft_share_actual_prompt_owner() {
        for draft in [false, true] {
            let fixture = Fixture::new(if draft {
                DraftKind::Deleted
            } else {
                DraftKind::Unsupported
            });
            let client = fixture.host.open_client();
            let selected = if draft {
                Some(fixture.draft(client).await)
            } else {
                None
            };
            let hold = selected.as_ref().map(|(hold, _)| *hold);
            if let Some((_, key)) = &selected {
                assert!(
                    fixture
                        .runtime()
                        .observe_canonical_session_writer(key)
                        .is_none()
                );
                assert_eq!(fixture.calls("session/new"), 1);
                assert_eq!(fixture.calls("session/prompt"), 0);
            }
            let started = if draft {
                // Two prepared sends cannot interleave settings for the
                // same selected draft, or accept two first turns.
                let ordinary_prompt = [PromptPart::text("Concurrent ordinary send")];
                let (first, duplicate, ordinary) = tokio::join!(
                    fixture.start(client, hold, Some(fixture.effects.clone())),
                    fixture.start(client, hold, Some(fixture.effects.clone())),
                    fixture.host.start_session_with(
                        client,
                        "scripted",
                        &fixture.cwd,
                        &[],
                        &ordinary_prompt,
                        hold,
                        None,
                        None,
                    ),
                );
                assert!(matches!(duplicate, Err(AgentRuntimeError::TurnActive)));
                assert!(matches!(ordinary, Err(AgentRuntimeError::TurnActive)));
                first.unwrap()
            } else {
                fixture
                    .start(client, hold, Some(fixture.effects.clone()))
                    .await
                    .unwrap()
            };
            let session = fixture.accepted(started, 0);
            if let Some((hold, key)) = selected {
                assert_eq!(session, key);
                // Releasing the original draft after promotion cannot
                // close its accepted user session or create another turn.
                fixture.host.release_draft(client, hold);
            }
            fixture.until(|| fixture.calls("session/prompt") == 1).await;
            assert_eq!(fixture.calls("session/new"), 1);
            assert_eq!(fixture.calls("session/set_config_option"), 1);
            assert_eq!(fixture.calls("session/delete"), 0);
            let receipts = fixture.effects.receipts.lock().unwrap();
            assert_eq!(
                fixture.effects.custody.lock().unwrap().as_slice(),
                &[(session.clone(), receipts[0].turn_id().to_owned())]
            );
            assert_eq!(
                fixture.effects.began.lock().unwrap()[0].mark,
                Some(TurnMark::AgentCommits)
            );
            drop(receipts);
            fixture.terminal(&session, 1).await;
            assert!(
                !fixture
                    .runtime()
                    .is_current_session_turn(&fixture.effects.receipts.lock().unwrap()[0])
            );
            assert!(
                fixture.effects.ended.lock().unwrap()[0].1,
                "the same ordinary turn retained its hold"
            );

            fixture
                .runtime()
                .prompt(&session, &[PromptPart::text("Later")])
                .unwrap();
            fixture.until(|| fixture.calls("session/prompt") == 2).await;
            assert!(
                !fixture
                    .runtime()
                    .is_current_session_turn(&fixture.effects.receipts.lock().unwrap()[0])
            );
            assert_eq!(fixture.effects.receipts.lock().unwrap().len(), 1);
            fixture.terminal(&session, 2).await;

            // The production-default start still uses its ordinary
            // fresh/draft flow without minting a producer receipt.
            let ordinary_draft = if draft {
                Some(fixture.draft(client).await)
            } else {
                None
            };
            let ordinary_hold = ordinary_draft.as_ref().map(|(hold, _)| *hold);
            let ordinary_settings = [SettingValue {
                setting: "model".into(),
                value: "next".into(),
            }];
            let ordinary_prompt = [PromptPart::text("Ordinary first send")];
            let ordinary_start = fixture.host.start_session_with(
                client,
                "scripted",
                &fixture.cwd,
                &ordinary_settings,
                &ordinary_prompt,
                ordinary_hold,
                None,
                None,
            );
            let ordinary = if draft {
                // Ordinary selected values also retain the actual same
                // reservation, so a prepared send cannot interleave.
                let (ordinary, prepared) =
                    tokio::join!(ordinary_start, fixture.start(client, ordinary_hold, None),);
                assert!(matches!(prepared, Err(AgentRuntimeError::TurnActive)));
                ordinary.unwrap()
            } else {
                ordinary_start.await.unwrap()
            };
            let SessionStart::Started {
                session: ordinary, ..
            } = ordinary
            else {
                panic!("not started")
            };
            if let Some((hold, key)) = ordinary_draft {
                assert_eq!(ordinary, key);
                fixture.host.release_draft(client, hold);
            }
            fixture.until(|| fixture.calls("session/prompt") == 3).await;
            assert_eq!(fixture.effects.receipts.lock().unwrap().len(), 1);
            assert_eq!(fixture.calls("session/set_config_option"), 2);
            assert_eq!(fixture.calls("session/new"), 2);
            fixture.terminal(&ordinary, 3).await;
            fixture.host.shutdown().await;
        }
    }

    #[tokio::test]
    async fn prepared_first_prompt_native_exact_closed_draft_falls_back_once_not_wrong_selection() {
        let fixture = Fixture::new(DraftKind::Traceless);
        let client = fixture.host.open_client();
        let other = fixture.host.open_client();
        let (hold, selected) = fixture.draft(client).await;
        assert!(fixture.start(other, Some(hold), None).await.is_err());
        assert!(
            fixture
                .host
                .start_session_observed(
                    client,
                    "scripted",
                    fixture._temp.path(),
                    &[],
                    &[PromptPart::text("foreign cwd")],
                    Some(hold),
                    None,
                    None,
                    None,
                    None,
                    fixture.observer(),
                )
                .await
                .is_err()
        );
        assert!(
            fixture
                .host
                .start_session_observed(
                    client,
                    "wrong-agent",
                    &fixture.cwd,
                    &[],
                    &[PromptPart::text("foreign agent")],
                    Some(hold),
                    None,
                    None,
                    None,
                    None,
                    fixture.observer(),
                )
                .await
                .is_err()
        );
        assert_eq!(fixture.calls("session/new"), 1);
        assert_eq!(fixture.calls("session/prompt"), 0);
        assert!(fixture.effects.receipts.lock().unwrap().is_empty());
        // Real transport/connection closes while the valid draft hold
        // remains. Only its original known-closed generation can fallback.
        let connection = fixture.host.resources.lock().unwrap().drafts[&hold]
            ._lease
            .connection();
        fixture
            .runtime()
            .close_connection(connection)
            .await
            .unwrap();
        assert_eq!(fixture.runtime().writers().writer(&selected), None);
        let session = fixture.accepted(fixture.start(client, Some(hold), None).await.unwrap(), 0);
        assert_ne!(selected, session);
        fixture.until(|| fixture.calls("session/prompt") == 1).await;
        assert_eq!(fixture.calls("session/new"), 2);
        assert!(fixture.start(client, Some(hold), None).await.is_err());
        assert_eq!(fixture.effects.receipts.lock().unwrap().len(), 1);
        fixture.terminal(&session, 1).await;
        fixture.host.release_draft(client, hold);
        assert!(fixture.start(client, Some(hold), None).await.is_err());
        fixture.host.shutdown().await;
    }

    #[tokio::test]
    async fn prepared_first_prompt_native_refusal_and_retirement_do_not_dispatch_or_leak_writer() {
        struct Refuse;
        impl PromptAdmission for Refuse {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                // Even a fallback-class error from custody is a
                // refusal, never another fresh provider prompt.
                Err(AgentRuntimeError::WriterRequired)
            }
        }
        struct Retire {
            host: Arc<AgentSessionHost>,
            client: AgentClientId,
            hold: u64,
        }
        impl PromptAdmission for Retire {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                self.host.release_draft(self.client, self.hold);
                Ok(())
            }
        }
        let fixture = Fixture::new(DraftKind::Deleted);
        let client = fixture.host.open_client();
        assert!(matches!(
            fixture
                .host
                .start_session_observed(
                    client,
                    "unavailable",
                    &fixture.cwd,
                    &[],
                    &[PromptPart::text("No start")],
                    None,
                    None,
                    None,
                    None,
                    None,
                    fixture.observer(),
                )
                .await
                .unwrap(),
            SessionStart::Unavailable { .. }
        ));
        assert_eq!(fixture.calls("session/new"), 0);
        // A fresh refused prompt goes through the existing close/delete
        // cleanup with no receipt and no extra writer.
        assert!(matches!(
            fixture.start(client, None, Some(Arc::new(Refuse))).await,
            Err(AgentRuntimeError::SessionOrigin { .. })
        ));
        let fresh = SessionKey::from_acp("scripted", "s1", false);
        assert_eq!(fixture.runtime().writers().writer(&fresh), None);
        assert_eq!(fixture.calls("session/delete"), 1);

        let (hold, selected) = fixture.draft(client).await;
        assert!(matches!(
            fixture
                .start(client, Some(hold), Some(Arc::new(Refuse)))
                .await,
            Err(AgentRuntimeError::SessionOrigin { .. })
        ));
        // Ordinary draft refusal keeps the exact unsent draft.
        assert_eq!(
            fixture.runtime().writers().writer(&selected),
            Some(Writer::Acp)
        );
        assert_eq!(
            fixture
                .host
                .draft_session_for(client, hold, "scripted", &fixture.cwd),
            Some(selected.clone())
        );
        assert!(
            fixture
                .start(
                    client,
                    Some(hold),
                    Some(Arc::new(Retire {
                        host: fixture.host.clone(),
                        client,
                        hold,
                    }))
                )
                .await
                .is_err()
        );
        fixture
            .until(|| {
                fixture.runtime().writers().writer(&selected).is_none()
                    && fixture.calls("session/delete") == 2
            })
            .await;
        assert_eq!(fixture.calls("session/new"), 2);
        assert_eq!(fixture.calls("session/prompt"), 0);
        assert!(fixture.effects.receipts.lock().unwrap().is_empty());
        assert!(fixture.effects.began.lock().unwrap().is_empty());
        fixture.host.shutdown().await;
    }
}
