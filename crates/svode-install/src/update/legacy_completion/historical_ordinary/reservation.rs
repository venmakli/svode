//! Prepared historical confirmation/reservation uses the ordinary
//! admission decision and one exact Pending writer. It has no authority
//! to release a live lease, publish, serve, or restart a runtime.

use super::*;
use std::cell::RefCell;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum ReservationCheckpoint {
    BeforeRename,
    AfterRename,
}

impl<'a> PreparedHistoricalOrdinary<'a> {
    // A known mixed or already-selected Waiting is idle publication
    // recovery, not a new live restart reservation.
    fn require_clean_waiting(&self, layout: &Layout) -> Result<Pending, InstallError> {
        self.reobserve(layout)?;
        let pending = self
            .pending()
            .filter(|pending| pending.phase == Phase::Waiting)
            .ok_or_else(update_changed)?;
        if !self.incomplete_stages().is_empty()
            || pending.previous.as_deref() != Some(self.verified.current.as_str())
            || pending.standalone != self.verified.standalone
        {
            return Err(update_in_progress());
        }
        if crate::legacy_retirement::verify_historical_launcher_pair(
            layout,
            self.root,
            &[self.current()],
            None,
        )? != self.verified.cut.namespace.1
        {
            return Err(unverified());
        }
        self.reobserve(layout)?;
        Ok(pending.clone())
    }

    #[allow(
        dead_code,
        reason = "prepared historical restart confirmation; production remains guarded"
    )]
    pub(in crate::update) fn confirm_waiting(
        self,
        layout: &Layout,
        confirmation: String,
    ) -> Result<Self, InstallError> {
        self.confirm_waiting_with(layout, confirmation, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn confirm_waiting_with_interruption(
        self,
        layout: &Layout,
        confirmation: String,
        checkpoint: impl FnMut(ReservationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        self.confirm_waiting_with(layout, confirmation, checkpoint)
    }

    fn confirm_waiting_with(
        self,
        layout: &Layout,
        confirmation: String,
        checkpoint: impl FnMut(ReservationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        let mut pending = self.require_clean_waiting(layout)?;
        // Ordinary confirmation validates the actual prior selection first.
        layout.require_previous(&pending)?;
        self.reobserve(layout)?;
        pending.confirm(confirmation);
        let checkpoint = RefCell::new(checkpoint);
        let path = layout.root().join(PENDING);
        self.write_pending_exact(
            layout,
            &pending,
            |temporary| (*checkpoint.borrow_mut())(ReservationCheckpoint::BeforeRename, temporary),
            || (*checkpoint.borrow_mut())(ReservationCheckpoint::AfterRename, &path),
        )
    }

    /// Consume only the actual verified Waiting read. A positive result is
    /// the exact post-Retiring observation for the later native lease handoff,
    /// not a candidate ID or a new serving credential.
    #[allow(
        dead_code,
        reason = "prepared historical reservation; lease release follows separately"
    )]
    pub(in crate::update) fn reserve_waiting(
        self,
        layout: &Layout,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
    ) -> Result<Option<Self>, InstallError> {
        self.reserve_waiting_with(layout, decide, has_work, || Ok(()), |_, _, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn reserve_waiting_with_interruption(
        self,
        layout: &Layout,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
        validation_fault: impl FnOnce() -> Result<(), InstallError>,
        checkpoint: impl FnMut(Phase, ReservationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<Self>, InstallError> {
        self.reserve_waiting_with(layout, decide, has_work, validation_fault, checkpoint)
    }

    fn reserve_waiting_with(
        self,
        layout: &Layout,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
        validation_fault: impl FnOnce() -> Result<(), InstallError>,
        checkpoint: impl FnMut(Phase, ReservationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<Self>, InstallError> {
        self.reobserve(layout)?;
        let Some(pending) = self.pending() else {
            return Ok(None);
        };
        // Keep the ordinary no-reservation behavior outside Waiting.
        if pending.phase != Phase::Waiting {
            return Ok(None);
        }
        let pending = self.require_clean_waiting(layout)?;
        let state = RefCell::new(Reservation {
            read: self,
            refused: None,
            known_failure: None,
        });
        let checkpoint = RefCell::new(checkpoint);
        let pending_path = layout.root().join(PENDING);
        let outcome = reserve_update(
            pending,
            |pending| {
                state.borrow_mut().require_exact(layout)?;
                let result = layout
                    .validate_restart_candidate(pending)
                    .and_then(|()| validation_fault());
                // reserve_update records Failed on validation error for its
                // ordinary callers. Only a real validator failure with an
                // unchanged exact historical cut may do that here.
                state.borrow_mut().require_exact(layout)?;
                if let Err(error) = &result {
                    state.borrow_mut().known_failure = Some(error.clone());
                }
                result
            },
            |pending| {
                let mut state = state.borrow_mut();
                state.require_exact(layout)?;
                let current = state.read.pending().ok_or_else(unverified)?;
                // No second transition decision: rely on reserve_update's
                // proposed phase, but its refs must remain the exact one
                // operation and a failure must be the actual known error.
                if pending.candidate != current.candidate
                    || pending.previous != current.previous
                    || pending.standalone != current.standalone
                {
                    return Err(unverified());
                }
                if pending.phase == Phase::Failed {
                    let mut failed = current.clone();
                    failed.fail(state.known_failure.as_ref().ok_or_else(unverified)?);
                    if &failed != pending {
                        return Err(unverified());
                    }
                }
                let read = state.read.write_pending_exact(
                    layout,
                    pending,
                    |temporary| {
                        (*checkpoint.borrow_mut())(
                            pending.phase,
                            ReservationCheckpoint::BeforeRename,
                            temporary,
                        )
                    },
                    || {
                        (*checkpoint.borrow_mut())(
                            pending.phase,
                            ReservationCheckpoint::AfterRename,
                            &pending_path,
                        )
                    },
                )?;
                state.read = read;
                Ok(())
            },
            |confirmation| {
                if state.borrow_mut().require_exact(layout).is_err() {
                    // The ordinary false branch will try its reset. The
                    // sticky refused observation prevents that write.
                    return false;
                }
                let accepted = decide(confirmation);
                if state.borrow_mut().require_exact(layout).is_err() {
                    return false;
                }
                accepted
            },
            || {
                if state.borrow_mut().require_exact(layout).is_err() {
                    return true;
                }
                let work = has_work();
                if state.borrow_mut().require_exact(layout).is_err() {
                    return true;
                }
                work
            },
        )?;
        let mut state = state.into_inner();
        // Even a branch with no write (e.g. work not yet consented) must
        // not turn a callback-observed changed state into a positive read.
        state.require_exact(layout)?;
        if let Some(candidate) = outcome {
            if !state.read.pending().is_some_and(|pending| {
                pending.phase == Phase::Retiring && pending.candidate == candidate
            }) {
                return Err(unverified());
            }
            Ok(Some(state.read))
        } else {
            Ok(None)
        }
    }
}

struct Reservation<'a> {
    read: PreparedHistoricalOrdinary<'a>,
    refused: Option<InstallError>,
    known_failure: Option<InstallError>,
}

impl Reservation<'_> {
    fn require_exact(&mut self, layout: &Layout) -> Result<(), InstallError> {
        if let Some(error) = &self.refused {
            return Err(error.clone());
        }
        if let Err(error) = self.read.reobserve(layout) {
            // Fail closed even if a later observation appears consistent;
            // do not turn an unknown validation/decision into a Failure
            // or an automatic Waiting reset.
            self.refused = Some(error.clone());
            return Err(error);
        }
        Ok(())
    }
}
