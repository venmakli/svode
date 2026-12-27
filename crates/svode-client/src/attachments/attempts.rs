//! Admission and cancellation before the server takes custody. The clock
//! is monotonic time supplied by the device, including in WebAssembly.
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use svode_protocol::RuntimeError;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Import,
    Chat,
}
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);
impl Stop {
    fn request(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

struct Entry {
    project: String,
    stop: Stop,
    pending: Option<Duration>,
}
#[derive(Default)]
pub struct Attempts(HashMap<(String, Kind, Uuid), Entry>);
impl Attempts {
    fn prune(&mut self, now: Duration) {
        self.0.retain(|_, entry| {
            entry
                .pending
                .is_none_or(|created| now.saturating_sub(created) < Duration::from_secs(60))
        });
    }

    fn full(&self, consumer: &str) -> bool {
        self.0
            .keys()
            .filter(|(label, _, _)| label == consumer)
            .count()
            >= 32
    }

    /// Cancel may overtake the original IPC. Consume that marker once and
    /// return None instead of opening the file.
    pub fn begin(
        &mut self,
        consumer: &str,
        project: &str,
        id: Uuid,
        kind: Kind,
        now: Duration,
    ) -> Result<Option<Stop>, RuntimeError> {
        self.prune(now);
        let key = (consumer.to_owned(), kind, id);
        if let Some(entry) = self.0.get(&key) {
            if entry.pending.is_none() || entry.project != project {
                return Err(RuntimeError::AddressDenied);
            }
            self.0.remove(&key);
            return Ok(None);
        }
        if self.full(consumer) {
            return Err(RuntimeError::TransportBusy);
        }
        let stop = Stop::default();
        self.0.insert(
            key,
            Entry {
                project: project.into(),
                stop: stop.clone(),
                pending: None,
            },
        );
        Ok(Some(stop))
    }
    pub fn cancel(&mut self, consumer: &str, project: &str, id: Uuid, kind: Kind, now: Duration) {
        self.prune(now);
        let key = (consumer.to_owned(), kind, id);
        if let Some(entry) = self.0.get(&key) {
            if entry.project == project {
                entry.stop.request();
            }
        } else if !self.full(consumer) {
            self.0.insert(
                key,
                Entry {
                    project: project.into(),
                    stop: Stop::default(),
                    pending: Some(now),
                },
            );
        }
    }
    pub fn release(&mut self, consumer: &str) {
        self.0.retain(|(label, _, _), entry| {
            if label != consumer {
                return true;
            }
            entry.stop.request();
            entry.pending.is_none()
        });
    }
    pub fn finish(&mut self, consumer: &str, id: Uuid, kind: Kind) {
        self.0.remove(&(consumer.into(), kind, id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_cannot_cross_copies_consumers_or_kinds() {
        let mut state = Attempts::default();
        let id = Uuid::nil();
        let now = Duration::ZERO;
        state.cancel("a", "left", id, Kind::Import, now);
        assert!(state.begin("a", "right", id, Kind::Import, now).is_err());
        let chat = state
            .begin("a", "left", id, Kind::Chat, now)
            .unwrap()
            .unwrap();
        assert!(
            state
                .begin("a", "left", id, Kind::Import, now)
                .unwrap()
                .is_none()
        );
        let other = state
            .begin("b", "left", id, Kind::Chat, now)
            .unwrap()
            .unwrap();
        state.cancel("a", "right", id, Kind::Chat, now);
        assert!(!chat.requested());
        state.release("a");
        assert!(chat.requested());
        assert!(!other.requested());
        assert!(state.begin("a", "left", id, Kind::Chat, now).is_err());
        state.finish("a", id, Kind::Chat);
        state.cancel("a", "left", id, Kind::Chat, now);
        assert!(
            state
                .begin("a", "left", id, Kind::Chat, Duration::from_secs(60))
                .unwrap()
                .is_some()
        );
    }
}
