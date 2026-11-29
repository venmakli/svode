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
