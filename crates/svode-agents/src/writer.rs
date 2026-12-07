//! Writer ownership (Stage 10 `02` C7): within one Svode process a native
//! session has at most one managed writer, an ACP connection or a managed
//! PTY. A claim is taken before a start or continuation and released with
//! the writer; the host supplies what it knows about external processes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};

use crate::identity::SessionKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writer {
    Acp,
    Pty,
}

/// Evidence about a process outside Svode writing to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalLiveness {
    /// A confirming check found no live external process.
    Free,
    /// Evidence of a live external process: manual fallback only.
    ExternalActive,
    /// No evidence either way; never treated as free.
    Unknown,
}

/// The user's explicit consent to continue while liveness is unknown. It
/// covers one attempt and is never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownLiveness {
    NotConfirmed,
    Confirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "reason",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WriterRefusal {
    /// The session already has this managed writer; go to it instead.
    WriterActive { writer: Writer },
    /// A process outside Svode writes to the session.
    ExternalActive,
    /// Liveness is unknown and the user has not confirmed this attempt.
    ConfirmationRequired,
}

/// What a claim holds: a canonical session, or a launch whose canonical id
/// is not known yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WriterTarget {
    Session(SessionKey),
    Launch(String),
}

/// The process-wide writer slots; clones share one registry.
#[derive(Clone, Default)]
pub struct WriterRegistry {
    slots: Arc<Mutex<Slots>>,
}

#[derive(Default)]
struct Slots {
    next: u64,
    held: HashMap<WriterTarget, Holder>,
}

#[derive(Clone, Copy)]
struct Holder {
    claim: u64,
    binding: u64,
    writer: Writer,
}

/// A held writer slot, released when dropped.
pub struct WriterClaim {
    slots: Arc<Mutex<Slots>>,
    id: u64,
    binding: u64,
    writer: Writer,
    target: WriterTarget,
}

/// An in-process observation of an exact claim at its current target.
///
/// This is not a claim or caller authority: it retains neither the writer
/// nor the registry, cannot be restored from an ID, and must be checked by
/// the accepting registry against the expected target and writer.
#[derive(Clone)]
pub struct WriterClaimWitness {
    slots: Weak<Mutex<Slots>>,
    id: u64,
    binding: u64,
    writer: Writer,
    target: WriterTarget,
}

impl WriterClaimWitness {
    /// Correlates the identity of a claim across a target change. This
    /// intentionally ignores the target binding and does not prove that
    /// either observation is current or that a promotion was authorized.
    pub fn same_claim_generation(&self, other: &Self) -> bool {
        self.slots.ptr_eq(&other.slots) && self.id == other.id && self.writer == other.writer
    }
}

impl WriterRegistry {
    /// Claims the session for `writer` before a start or continuation. A
    /// managed writer wins over any evidence; external evidence refuses
    /// both writers; unknown liveness needs the user's confirmation for an
    /// ACP continuation only — terminal resume runs the same native CLI the
    /// user would start by hand, with its own guards.
    pub fn claim(
        &self,
        key: &SessionKey,
        writer: Writer,
        liveness: ExternalLiveness,
        unknown: UnknownLiveness,
    ) -> Result<WriterClaim, WriterRefusal> {
        let mut slots = self.slots.lock().unwrap();
        let target = WriterTarget::Session(key.clone());
        if let Some(holder) = slots.held.get(&target) {
            return Err(WriterRefusal::WriterActive {
                writer: holder.writer,
            });
        }
        match (liveness, writer, unknown) {
            (ExternalLiveness::ExternalActive, _, _) => Err(WriterRefusal::ExternalActive),
            (ExternalLiveness::Unknown, Writer::Acp, UnknownLiveness::NotConfirmed) => {
                Err(WriterRefusal::ConfirmationRequired)
            }
            _ => Ok(self.hold(&mut slots, target, writer)),
        }
    }

    /// Claims a new launch before its process starts; the claim moves to
    /// the canonical session with [`WriterClaim::bind`].
    pub fn claim_launch(
        &self,
        launch_id: &str,
        writer: Writer,
    ) -> Result<WriterClaim, WriterRefusal> {
        let mut slots = self.slots.lock().unwrap();
        let target = WriterTarget::Launch(launch_id.to_string());
        if let Some(holder) = slots.held.get(&target) {
            return Err(WriterRefusal::WriterActive {
                writer: holder.writer,
            });
        }
        Ok(self.hold(&mut slots, target, writer))
    }

    /// The managed writer of the session, if any.
    pub fn writer(&self, key: &SessionKey) -> Option<Writer> {
        self.slots
            .lock()
            .unwrap()
            .held
            .get(&WriterTarget::Session(key.clone()))
            .map(|holder| holder.writer)
    }

    /// Checks an observation against this registry's exact live slot. The
    /// result is a point-in-time observation under the same mutex as binding
    /// and release, not a hold or authorization for a later action.
    pub fn is_current_witness(
        &self,
        witness: &WriterClaimWitness,
        target: &WriterTarget,
        writer: Writer,
    ) -> bool {
        if !witness.slots.ptr_eq(&Arc::downgrade(&self.slots))
            || &witness.target != target
            || witness.writer != writer
        {
            return false;
        }
        let Ok(slots) = self.slots.lock() else {
            return false;
        };
        slots.held.get(target).is_some_and(|holder| {
            holder.claim == witness.id
                && holder.binding == witness.binding
                && holder.writer == writer
        })
    }

    fn hold(&self, slots: &mut Slots, target: WriterTarget, writer: Writer) -> WriterClaim {
        slots.next = slots
            .next
            .checked_add(1)
            .expect("writer claim generation exhausted");
        let id = slots.next;
        slots.held.insert(
            target.clone(),
            Holder {
                claim: id,
                binding: 0,
                writer,
            },
        );
        WriterClaim {
            slots: self.slots.clone(),
            id,
            binding: 0,
            writer,
            target,
        }
    }
}

impl WriterClaim {
    pub fn writer(&self) -> Writer {
        self.writer
    }

    pub fn target(&self) -> &WriterTarget {
        &self.target
    }

    /// Observes this claim's generation and current target binding without
    /// extending its lifetime.
    pub fn witness(&self) -> WriterClaimWitness {
        WriterClaimWitness {
            slots: Arc::downgrade(&self.slots),
            id: self.id,
            binding: self.binding,
            writer: self.writer,
            target: self.target.clone(),
        }
    }

    /// Moves a provisional launch claim to its canonical session once the
    /// id is known. The launch's own process is already the writer, so only
    /// another managed writer of that session refuses the move; the claim
    /// then stays on its launch.
    pub fn bind(&mut self, key: &SessionKey) -> Result<(), WriterRefusal> {
        let target = WriterTarget::Session(key.clone());
        if self.target == target {
            return Ok(());
        }
        let mut slots = self.slots.lock().unwrap();
        if let Some(holder) = slots.held.get(&target) {
            return Err(WriterRefusal::WriterActive {
                writer: holder.writer,
            });
        }
        // Moving back to a previously held target must not revive an old
        // observation of it, even though the claim's identity is unchanged.
        let binding = self
            .binding
            .checked_add(1)
            .expect("writer target binding exhausted");
        slots.held.remove(&self.target);
        slots.held.insert(
            target.clone(),
            Holder {
                claim: self.id,
                binding,
                writer: self.writer,
            },
        );
        self.binding = binding;
        self.target = target;
        Ok(())
    }
}

impl Drop for WriterClaim {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap();
        if slots
            .held
            .get(&self.target)
            .is_some_and(|holder| holder.claim == self.id)
        {
            slots.held.remove(&self.target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::IdentityNamespace;

    fn key(id: &str) -> SessionKey {
        SessionKey {
            agent: "codex".into(),
            namespace: IdentityNamespace::Native,
            session_id: id.into(),
        }
    }

    const UNCONFIRMED: UnknownLiveness = UnknownLiveness::NotConfirmed;

    #[test]
    fn a_session_never_gets_a_second_writer_in_either_direction() {
        let registry = WriterRegistry::default();
        let pty = registry
            .claim(
                &key("s1"),
                Writer::Pty,
                ExternalLiveness::Unknown,
                UNCONFIRMED,
            )
            .unwrap();
        assert_eq!(
            registry
                .claim(&key("s1"), Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
                .err(),
            Some(WriterRefusal::WriterActive {
                writer: Writer::Pty
            })
        );
        drop(pty);

        let _acp = registry
            .claim(&key("s1"), Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
            .unwrap();
        assert_eq!(registry.writer(&key("s1")), Some(Writer::Acp));
        assert_eq!(
            registry
                .claim(
                    &key("s1"),
                    Writer::Pty,
                    ExternalLiveness::Unknown,
                    UNCONFIRMED
                )
                .err(),
            Some(WriterRefusal::WriterActive {
                writer: Writer::Acp
            })
        );
        assert!(
            registry
                .claim(
                    &key("s2"),
                    Writer::Pty,
                    ExternalLiveness::Unknown,
                    UNCONFIRMED
                )
                .is_ok()
        );
    }

    #[test]
    fn external_evidence_refuses_both_writers() {
        let registry = WriterRegistry::default();
        for writer in [Writer::Acp, Writer::Pty] {
            assert_eq!(
                registry
                    .claim(
                        &key("s1"),
                        writer,
                        ExternalLiveness::ExternalActive,
                        UnknownLiveness::Confirmed
                    )
                    .err(),
                Some(WriterRefusal::ExternalActive)
            );
        }
        assert_eq!(registry.writer(&key("s1")), None);
    }

    #[test]
    fn unknown_liveness_needs_confirmation_for_acp_only_and_for_one_attempt() {
        let registry = WriterRegistry::default();
        assert_eq!(
            registry
                .claim(
                    &key("s1"),
                    Writer::Acp,
                    ExternalLiveness::Unknown,
                    UNCONFIRMED
                )
                .err(),
            Some(WriterRefusal::ConfirmationRequired)
        );
        let confirmed = registry
            .claim(
                &key("s1"),
                Writer::Acp,
                ExternalLiveness::Unknown,
                UnknownLiveness::Confirmed,
            )
            .unwrap();
        drop(confirmed);
        // The confirmation is not remembered.
        assert_eq!(
            registry
                .claim(
                    &key("s1"),
                    Writer::Acp,
                    ExternalLiveness::Unknown,
                    UNCONFIRMED
                )
                .err(),
            Some(WriterRefusal::ConfirmationRequired)
        );
        // Terminal resume keeps today's behaviour.
        assert!(
            registry
                .claim(
                    &key("s1"),
                    Writer::Pty,
                    ExternalLiveness::Unknown,
                    UNCONFIRMED
                )
                .is_ok()
        );
    }

    #[test]
    fn free_liveness_lets_acp_continue_without_confirmation() {
        let registry = WriterRegistry::default();
        assert!(
            registry
                .claim(&key("s1"), Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
                .is_ok()
        );
    }

    #[test]
    fn a_launch_claim_moves_to_its_canonical_session() {
        let registry = WriterRegistry::default();
        let mut launch = registry.claim_launch("launch-1", Writer::Pty).unwrap();
        assert!(registry.claim_launch("launch-1", Writer::Pty).is_err());
        launch.bind(&key("s1")).unwrap();
        assert_eq!(launch.target(), &WriterTarget::Session(key("s1")));
        assert_eq!(registry.writer(&key("s1")), Some(Writer::Pty));
        // The launch slot is free again and binding twice is a no-op.
        drop(registry.claim_launch("launch-1", Writer::Pty).unwrap());
        launch.bind(&key("s1")).unwrap();
        drop(launch);
        assert_eq!(registry.writer(&key("s1")), None);
    }

    #[test]
    fn a_launch_keeps_its_claim_when_the_session_has_another_writer() {
        let registry = WriterRegistry::default();
        let _acp = registry
            .claim(&key("s1"), Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
            .unwrap();
        let mut launch = registry.claim_launch("launch-1", Writer::Pty).unwrap();
        assert_eq!(
            launch.bind(&key("s1")),
            Err(WriterRefusal::WriterActive {
                writer: Writer::Acp
            })
        );
        assert_eq!(
            launch.target(),
            &WriterTarget::Launch("launch-1".to_string())
        );
        assert_eq!(registry.writer(&key("s1")), Some(Writer::Acp));
    }

    #[test]
    fn witness_checks_the_exact_registry_target_and_writer() {
        let first = WriterRegistry::default();
        let second = WriterRegistry::default();
        let a = first.claim_launch("same", Writer::Acp).unwrap();
        let b = second.claim_launch("same", Writer::Acp).unwrap();
        // Both registries allocate their first local generation.
        assert_eq!(a.id, b.id);
        let observed = a.witness();
        assert!(first.is_current_witness(&observed, a.target(), Writer::Acp));
        assert!(
            first
                .clone()
                .is_current_witness(&observed, a.target(), Writer::Acp)
        );
        assert!(!second.is_current_witness(&observed, b.target(), Writer::Acp));
        assert!(!observed.same_claim_generation(&b.witness()));
        assert!(!first.is_current_witness(&observed, a.target(), Writer::Pty));
        assert!(!first.is_current_witness(
            &observed,
            &WriterTarget::Launch("other".into()),
            Writer::Acp,
        ));
    }

    #[test]
    fn witness_does_not_survive_release_and_reclaim_of_the_same_target() {
        let registry = WriterRegistry::default();
        let session = key("s1");
        let target = WriterTarget::Session(session.clone());
        let claim = registry
            .claim(&session, Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
            .unwrap();
        let observed = claim.witness();
        assert!(registry.is_current_witness(&observed, &target, Writer::Acp));
        drop(claim);
        assert!(!registry.is_current_witness(&observed, &target, Writer::Acp));
        let next = registry
            .claim(&session, Writer::Acp, ExternalLiveness::Free, UNCONFIRMED)
            .unwrap();
        assert!(!observed.same_claim_generation(&next.witness()));
        assert!(!registry.is_current_witness(&observed, &target, Writer::Acp));
        assert!(registry.is_current_witness(&next.witness(), &target, Writer::Acp));
    }

    #[test]
    fn binding_correlates_the_claim_without_promoting_its_old_witness() {
        let registry = WriterRegistry::default();
        let mut launch = registry.claim_launch("launch", Writer::Acp).unwrap();
        let provisional = launch.witness();
        let provisional_target = launch.target().clone();
        assert!(registry.is_current_witness(&provisional, &provisional_target, Writer::Acp));

        launch.bind(&key("native")).unwrap();
        let native = launch.witness();
        assert!(provisional.same_claim_generation(&native));
        assert!(!registry.is_current_witness(&provisional, &provisional_target, Writer::Acp));
        assert!(!registry.is_current_witness(&provisional, launch.target(), Writer::Acp));
        assert!(registry.is_current_witness(&native, launch.target(), Writer::Acp));

        // Binding the same target is an existing no-op, not a new binding.
        launch.bind(&key("native")).unwrap();
        assert!(registry.is_current_witness(&native, launch.target(), Writer::Acp));
        let target = launch.target().clone();
        drop(launch);
        assert!(!registry.is_current_witness(&native, &target, Writer::Acp));
        // Historical correlation is not live authority.
        assert!(provisional.same_claim_generation(&native));
    }

    #[test]
    fn relinking_back_to_an_old_target_does_not_revive_its_witness() {
        let registry = WriterRegistry::default();
        let mut claim = registry
            .claim(&key("a"), Writer::Pty, ExternalLiveness::Free, UNCONFIRMED)
            .unwrap();
        let a = claim.witness();
        let a_target = claim.target().clone();
        claim.bind(&key("b")).unwrap();
        let b = claim.witness();
        let b_target = claim.target().clone();
        assert!(!registry.is_current_witness(&a, &a_target, Writer::Pty));
        assert!(registry.is_current_witness(&b, &b_target, Writer::Pty));

        claim.bind(&key("a")).unwrap();
        let relinked = claim.witness();
        assert!(a.same_claim_generation(&relinked));
        assert!(!registry.is_current_witness(&a, &a_target, Writer::Pty));
        assert!(!registry.is_current_witness(&b, &b_target, Writer::Pty));
        assert!(registry.is_current_witness(&relinked, &a_target, Writer::Pty));
    }

    #[test]
    fn a_refused_bind_preserves_the_original_live_witness() {
        let registry = WriterRegistry::default();
        let mut launch = registry.claim_launch("launch", Writer::Acp).unwrap();
        let observed = launch.witness();
        let _other = registry
            .claim(
                &key("native"),
                Writer::Pty,
                ExternalLiveness::Free,
                UNCONFIRMED,
            )
            .unwrap();
        assert_eq!(
            launch.bind(&key("native")),
            Err(WriterRefusal::WriterActive {
                writer: Writer::Pty
            }),
        );
        assert!(registry.is_current_witness(&observed, launch.target(), Writer::Acp));
    }

    #[test]
    fn a_witness_retains_neither_the_claim_nor_the_registry() {
        let registry = WriterRegistry::default();
        let claim = registry.claim_launch("launch", Writer::Acp).unwrap();
        let strong_count = Arc::strong_count(&registry.slots);
        let observed = claim.witness();
        let clone = observed.clone();
        assert_eq!(Arc::strong_count(&registry.slots), strong_count);
        let target = claim.target().clone();
        drop(claim);
        assert!(!registry.is_current_witness(&observed, &target, Writer::Acp));
        let next = registry.claim_launch("launch", Writer::Acp).unwrap();
        drop(next);
        drop(registry);
        assert!(observed.slots.upgrade().is_none());
        assert!(clone.slots.upgrade().is_none());
    }

    #[test]
    fn concurrent_observation_does_not_keep_a_released_generation_current() {
        use std::sync::Barrier;
        use std::thread;

        let registry = WriterRegistry::default();
        let claim = registry.claim_launch("launch", Writer::Acp).unwrap();
        let observed = claim.witness();
        let target = claim.target().clone();
        let ready = Barrier::new(2);
        let replaced = Barrier::new(2);
        thread::scope(|scope| {
            let observer = scope.spawn(|| {
                let before = registry.is_current_witness(&observed, &target, Writer::Acp);
                ready.wait();
                // This observation may linearize on either side of Drop.
                let _ = registry.is_current_witness(&observed, &target, Writer::Acp);
                replaced.wait();
                let after = registry.is_current_witness(&observed, &target, Writer::Acp);
                (before, after)
            });
            ready.wait();
            drop(claim);
            let next = registry.claim_launch("launch", Writer::Acp);
            replaced.wait();
            let (before, after) = observer.join().unwrap();
            assert!(before);
            assert!(!after);
            let next = next.unwrap();
            assert!(registry.is_current_witness(&next.witness(), &target, Writer::Acp));
        });
    }
}
