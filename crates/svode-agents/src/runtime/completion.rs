//! An ordinary interactive turn settles after the last host hold (including
//! deferred version writes) is released. Replays never produce a receipt.
use super::*;
use tokio::sync::watch;

#[derive(Clone)]
pub struct TurnReceipt {
    pub id: String,
    pub settled: watch::Receiver<Option<StopReason>>,
}

pub struct InteractiveSession {
    pub writer: SessionWriterWitness,
    pub lease: ConnectionLease,
    pub latest: Option<TurnReceipt>,
    pub active: Option<SessionTurnWitness>,
    pub pending: bool,
    pub cancelling: bool,
}

pub(super) struct Settlement {
    pub hold: Option<TurnHold>,
    pub outcome: Mutex<StopReason>,
    pub settled: watch::Sender<Option<StopReason>>,
}

impl Drop for Settlement {
    fn drop(&mut self) {
        drop(self.hold.take());
        self.settled
            .send_replace(Some(*self.outcome.lock().unwrap()));
    }
}

impl AgentRuntime {
    pub fn interactive_session(&self, key: &SessionKey) -> Option<InteractiveSession> {
        let writer = self.observe_canonical_session_writer(key)?;
        let session = writer.session.upgrade()?;
        if !session.connection.interactive {
            return None;
        }
        let projection = session.projection.lock().unwrap();
        let latest = session.latest.lock().unwrap().clone();
        let active = if projection.turn_active() {
            let turn = latest.as_ref()?;
            if !projection.is_active_turn(&turn.id) {
                return None;
            }
            Some(SessionTurnWitness {
                writer: writer.clone(),
                turn_id: turn.id.clone(),
            })
        } else {
            None
        };
        self.with_current_prompt_writer(&writer, &session, false, || InteractiveSession {
            writer: writer.clone(),
            lease: ConnectionLease::new(writer.connection_id, session.connection.clone()),
            latest,
            active,
            pending: projection.pending().is_some(),
            cancelling: projection.cancel_requested(),
        })
    }

    pub fn same_session_writer(&self, writer: &SessionWriterWitness) -> bool {
        self.is_current_session_writer(writer, writer.connection_id, &writer.key)
    }
}
