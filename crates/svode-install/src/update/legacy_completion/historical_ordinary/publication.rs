//! Prepared ordinary idle publication and prior rollback through the same
//! native stable/journal writer. Live restart retains Booting; neither
//! prepared path enables GC or serving.

use super::inherited_origin::RestartOriginWriter;
use super::*;
use crate::layout::{StableLeafContents, StableLeafObserver, StableWriteFailure, StagedStableLeaf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum PublicationCheckpoint {
    BeforeStage,
    BeforeRename,
    AfterRename,
    BeforeRemovePending,
    AfterRemovePending,
    BeforePhaseWrite,
    BeforePhaseRename,
    AfterPhaseRename,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Forward,
    Restore,
    // Ordinary forward current-switch failure restores standby first,
    // before restoring immutable previous launcher bytes. This boundary
    // is used only after an exact known write/validation failure.
    RestoreForwardStandby,
}

impl PreparedHistoricalOrdinary<'_> {
    #[allow(dead_code, reason = "prepared idle recovery; serving remains disabled")]
    pub(in crate::update) fn recover_idle(self, layout: &Layout) -> Result<bool, InstallError> {
        self.recover_idle_with(layout, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn recover_idle_with_interruption(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<bool, InstallError> {
        self.recover_idle_with(layout, interrupt)
    }

    fn recover_idle_with(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<bool, InstallError> {
        self.reobserve(layout)?;
        let Some(pending) = self.pending().cloned() else {
            return Ok(false);
        };
        if !self.incomplete_stages().is_empty() {
            return Err(update_in_progress());
        }
        let candidate = self
            .runtime(&pending.candidate)
            .cloned()
            .ok_or_else(unverified)?;
        let previous = self
            .runtime(pending.previous.as_deref().ok_or_else(unverified)?)
            .cloned()
            .ok_or_else(unverified)?;
        let Some(idle) = layout.try_idle_installation()? else {
            self.reobserve(layout)?;
            return Ok(false);
        };
        // The native ordinary idle owner must hold the same generation
        // as the original transaction-borrowed historical observation.
        let read = layout.prepare_historical_ordinary(self.transaction, &idle)?;
        if read.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        let mut publisher = IdlePublication {
            layout,
            read,
            pending,
            candidate,
            previous,
            intent: Intent::Forward,
            known_failure: false,
            interrupt,
        };
        match publisher.pending.phase {
            Phase::Waiting | Phase::Retiring => publisher.finish_forward(),
            Phase::Booting => {
                publisher.restore_previous()?;
                publisher.record_failed(&interrupted_restart(), true)?;
                Ok(false)
            }
            Phase::Failed => {
                publisher.intent = Intent::Restore;
                if !publisher.selection_complete()? {
                    publisher.restore_previous()?;
                }
                // Preserve the actual durable Failure and error, including
                // its identity. Never replay its candidate or erase it.
                Ok(false)
            }
        }
    }
}

/// The accepted .3a reservation is carried by its original native
/// parent transaction and prior RuntimeLease. No new lock or caller
/// receipt/ID can reconstruct this one-shot handoff.
#[allow(dead_code, reason = "prepared live restart; serving remains disabled")]
pub(in crate::update) struct PreparedHistoricalRestart {
    transaction: Option<File>,
    prior: Option<RuntimeLease>,
    verified: Box<VerifiedHistorical>,
    used: bool,
}

impl Layout {
    /// The same ordinary try-lock and .3a decision own reservation. On
    /// refusal, the caller still owns its live RuntimeLease. Only the
    /// exact positive Retiring read can move those actual descriptors
    /// into the prepared restart owner without unlocking either.
    #[allow(dead_code, reason = "prepared live restart; serving remains disabled")]
    pub(in crate::update) fn reserve_historical_restart(
        &self,
        prior: &mut Option<RuntimeLease>,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
    ) -> Result<Option<PreparedHistoricalRestart>, InstallError> {
        let Some(transaction) = self.try_installation_lock()? else {
            return Ok(None);
        };
        let lease = prior.as_ref().ok_or_else(unverified)?;
        let read = self.prepare_historical_ordinary(&transaction, &lease.0)?;
        let Some(retiring) = read.reserve_waiting(self, decide, has_work)? else {
            return Ok(None);
        };
        let verified = retiring.reobserve(self)?.verified;
        drop(retiring);
        // End the borrows without releasing a native lock. The parent
        // transaction is not dropped/reacquired between this acceptance
        // and the later explicit publication.
        Ok(Some(PreparedHistoricalRestart {
            transaction: Some(transaction),
            prior: Some(prior.take().ok_or_else(unverified)?),
            verified,
            used: false,
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum RestartTransferCheckpoint {
    BeforeRelease,
    AfterRelease,
    Exclusive,
    BeforeShared,
    Shared,
}

#[allow(dead_code, reason = "prepared live restart; serving remains disabled")]
impl PreparedHistoricalRestart {
    /// Called only after the ordinary lifecycle owner closes admission and
    /// releases its projects; a successful reservation by itself was not
    /// proof of cessation. Return the existing actual restart tuple, not
    /// serving permission. The .3c inherited owner must validate again.
    pub(in crate::update) fn publish(
        &mut self,
        layout: &Layout,
    ) -> Result<(File, File, PathBuf, File), InstallError> {
        self.publish_with(layout, |_, _| Ok(()), |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn publish_with_interruption(
        &mut self,
        layout: &Layout,
        transfer: impl FnMut(RestartTransferCheckpoint, Option<&File>) -> Result<(), InstallError>,
        publication: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<(File, File, PathBuf, File), InstallError> {
        self.publish_with(layout, transfer, publication)
    }

    fn publish_with(
        &mut self,
        layout: &Layout,
        mut transfer: impl FnMut(RestartTransferCheckpoint, Option<&File>) -> Result<(), InstallError>,
        publication: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<(File, File, PathBuf, File), InstallError> {
        // Refusal is sticky. Until the exact pre-release cut is verified,
        // keep both actual descriptors in the owner (no implicit close of
        // a live prior lease on a failed observation).
        if std::mem::replace(&mut self.used, true) {
            return Err(update_changed());
        }
        let transaction = self.transaction.as_ref().ok_or_else(unverified)?;
        let prior = self.prior.as_ref().ok_or_else(unverified)?;
        transfer(RestartTransferCheckpoint::BeforeRelease, Some(&prior.0))?;
        // Native same-open checks in the historical observation bind both
        // the prior serving descriptor and the parent transaction before
        // explicitly unlocking this (and only this) prior lease.
        let read = layout.prepare_historical_ordinary(transaction, &prior.0)?;
        if read.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        let pending = read
            .pending()
            .filter(|pending| pending.phase == Phase::Retiring)
            .cloned()
            .ok_or_else(update_changed)?;
        // The exact accepted cut already binds the clean Waiting→
        // Retiring prior/current/standby/launcher proof from .3a. Reuse
        // the actual ordinary previous-selection validation as well.
        layout.require_previous(&pending)?;
        read.reobserve(layout)?;
        drop(read);
        // Explicit release consumes only the verified original lease.
        // After this boundary the prior owner cannot be returned or reused.
        let transaction = self.transaction.take().ok_or_else(unverified)?;
        let prior = self.prior.take().ok_or_else(unverified)?;
        prior.release(layout.root())?;
        transfer(RestartTransferCheckpoint::AfterRelease, None)?;
        let idle = layout.require_restart_idle_installation()?;
        transfer(RestartTransferCheckpoint::Exclusive, Some(&idle))?;
        // A replacement root, parent, receipt, runtime, selector, pending
        // or launcher cut between SH release and EX acquisition is not
        // this historical operation, even if the logical IDs are equal.
        let read = layout.prepare_historical_ordinary(&transaction, &idle)?;
        if read.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        let candidate = read
            .runtime(&pending.candidate)
            .cloned()
            .ok_or_else(unverified)?;
        let previous = read
            .runtime(pending.previous.as_deref().ok_or_else(unverified)?)
            .cloned()
            .ok_or_else(unverified)?;
        let executable = candidate.server_binary();
        let mut publisher = IdlePublication {
            layout,
            read,
            pending,
            candidate,
            previous,
            intent: Intent::Forward,
            known_failure: false,
            interrupt: publication,
        };
        let mut booting = publisher.pending.clone();
        booting.phase = Phase::Booting;
        let (origin_writer, origin) = RestartOriginWriter::prepare(&publisher.read, &booting)?;
        booting.historical_restart_origin = Some(origin);
        publisher.write_phase_exact(booting)?;
        // The same prior validation, stable leaf writer, and exact
        // known-failure rollback as idle publication, WITHOUT pending
        // removal. Booting must survive until the inherited owner decides.
        publisher.publish_forward()?;
        transfer(RestartTransferCheckpoint::BeforeShared, Some(&idle))?;
        publisher.require_complete_selection()?;
        // Use the exact same open native root descriptor as ordinary
        // restart handoff; never close/reopen it for the shared lease.
        idle.lock_shared()
            .map_err(|error| InstallError::io(layout.root(), error))?;
        transfer(RestartTransferCheckpoint::Shared, Some(&idle))?;
        publisher.require_complete_selection()?;
        let inherited = origin_writer.seal(&publisher.read)?;
        publisher.read.reobserve(layout)?;
        drop(publisher);
        Ok((transaction, idle, executable, inherited))
    }
}

impl PreparedHistoricalInheritedOrigin {
    /// Complete the exact inherited Booting operation without reacquiring a
    /// root lease. The host's source guard makes additional native image
    /// observations; it cannot reconstruct this one-use origin.
    pub fn finish_prepared(
        self,
        mut require_loaded_source: impl FnMut() -> Result<(), InstallError>,
    ) -> Result<RuntimeLease, InstallError> {
        require_loaded_source()?;
        let read = self.read()?;
        let pending = read.pending().cloned().ok_or_else(unverified)?;
        let candidate = read.current().clone();
        let previous = read
            .runtime(pending.previous.as_deref().ok_or_else(unverified)?)
            .cloned()
            .ok_or_else(unverified)?;
        require_loaded_source()?;
        let mut publisher = IdlePublication {
            layout: &self.layout,
            read,
            pending,
            candidate,
            previous,
            intent: Intent::Forward,
            known_failure: false,
            interrupt: |_, _: &Path| require_loaded_source(),
        };
        // The same descriptor-bound removal/readback as idle completion.
        // Booting is already published; no selector writes or GC here.
        publisher.remove_completed_pending()?;
        drop(publisher);
        require_loaded_source()?;
        Ok(RuntimeLease(self.root))
    }

    /// Roll back only the exact inherited candidate whose startup failed.
    /// Releasing this root is not proof that another reader is gone.
    pub fn cancel_prepared(
        self,
        reason: &str,
        mut require_loaded_source: impl FnMut() -> Result<(), InstallError>,
    ) -> Result<PathBuf, InstallError> {
        require_loaded_source()?;
        self.recheck()?;
        require_loaded_source()?;
        let Self {
            layout,
            transaction,
            root,
            verified,
        } = self;
        RuntimeLease(root).release(layout.root())?;
        let idle = layout.try_idle_installation()?.ok_or_else(|| {
            InstallError::new(
                "INSTALL_RUNTIME_BUSY",
                "Another runtime is serving the installation",
            )
        })?;
        let read = layout.prepare_historical_ordinary(&transaction, &idle)?;
        if read.verified.cut != verified.cut {
            return Err(unverified());
        }
        let pending = read.pending().cloned().ok_or_else(unverified)?;
        let candidate = read.current().clone();
        let previous = read
            .runtime(pending.previous.as_deref().ok_or_else(unverified)?)
            .cloned()
            .ok_or_else(unverified)?;
        let binary = previous.server_binary();
        require_loaded_source()?;
        let mut publisher = IdlePublication {
            layout: &layout,
            read,
            pending,
            candidate,
            previous,
            intent: Intent::Restore,
            known_failure: false,
            interrupt: |_, _: &Path| require_loaded_source(),
        };
        publisher.restore_previous()?;
        publisher.record_failed_reason(reason.to_owned(), true)?;
        drop(publisher);
        require_loaded_source()?;
        Ok(binary)
    }
}

struct IdlePublication<'layout, 'cut, F> {
    layout: &'layout Layout,
    read: PreparedHistoricalOrdinary<'cut>,
    pending: Pending,
    candidate: Runtime,
    previous: Runtime,
    intent: Intent,
    known_failure: bool,
    interrupt: F,
}

impl<F> IdlePublication<'_, '_, F>
where
    F: FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
{
    fn current_is_candidate(&self) -> bool {
        self.read.verified.current == self.pending.candidate
    }

    fn require_current_previous(&self) -> Result<(), InstallError> {
        if self.pending.previous.as_deref() != Some(self.read.verified.current.as_str()) {
            return Err(unverified());
        }
        Ok(())
    }

    fn target_runtime(&self) -> &Runtime {
        match self.intent {
            Intent::Forward => &self.candidate,
            Intent::Restore | Intent::RestoreForwardStandby => &self.previous,
        }
    }

    fn target_current(&self) -> &str {
        match self.intent {
            Intent::Forward => &self.pending.candidate,
            Intent::Restore | Intent::RestoreForwardStandby => {
                self.pending.previous.as_deref().expect("verified previous")
            }
        }
    }

    fn target_standby(&self) -> Option<&str> {
        if self.intent == Intent::Forward && self.candidate.record.kind == RuntimeKind::Standalone {
            Some(&self.pending.candidate)
        } else {
            self.pending.standalone.as_deref()
        }
    }

    fn expected_selector(&self, link: &str) -> Result<Option<&str>, InstallError> {
        match link {
            layout::CURRENT if self.intent != Intent::RestoreForwardStandby => {
                Ok(Some(self.target_current()))
            }
            layout::STANDALONE => Ok(self.target_standby()),
            _ => Err(unverified()),
        }
    }

    fn actual_selector(&self, link: &str) -> Result<Option<&str>, InstallError> {
        match link {
            layout::CURRENT => Ok(Some(self.read.verified.current.as_str())),
            layout::STANDALONE => Ok(self.read.verified.standalone.as_deref()),
            _ => Err(unverified()),
        }
    }

    fn require_launchers(&self, runtime: &Runtime) -> Result<(), InstallError> {
        let observed = crate::legacy_retirement::verify_historical_launcher_pair(
            self.layout,
            self.read.root,
            &[runtime],
            None,
        )?;
        if observed != self.read.verified.cut.namespace.1 {
            return Err(unverified());
        }
        Ok(())
    }

    fn selection_complete(&self) -> Result<bool, InstallError> {
        self.read.reobserve(self.layout)?;
        if self.read.pending() != Some(&self.pending) {
            return Err(unverified());
        }
        if self.read.verified.current != self.target_current()
            || self.read.verified.standalone.as_deref() != self.target_standby()
        {
            return Ok(false);
        }
        let complete = self.require_launchers(self.target_runtime()).is_ok();
        // A recognized mixed cut is not completion. Do not absorb a
        // changed/unknown proof as merely incomplete.
        self.read.reobserve(self.layout)?;
        Ok(complete)
    }

    // Previously written leaves may have survived an interruption before a
    // directory barrier. Synchronize exact already-installed files, never
    // rewrite another occurrence solely to obtain durability.
    fn sync_launchers(&self, runtime: &Runtime) -> Result<(), InstallError> {
        self.require_launchers(runtime)?;
        let path = self.layout.root().join("bin");
        let directory = open_optional_directory(self.read.root, c"bin")?.ok_or_else(unverified)?;
        let cut = &self.read.verified.cut.namespace.1;
        if owned_directory(&path, &directory)? != cut.directory {
            return Err(unverified());
        }
        for name in crate::LAUNCHERS {
            let leaf = CString::new(name).expect("constant");
            let file = open_at(
                &directory,
                &leaf,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0,
            )
            .map_err(|_| unverified())?;
            let file_path = path.join(name);
            let identity = &cut.leaves.get(name).ok_or_else(unverified)?.0;
            if &ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                &file_path, &file,
            )?) != identity
            {
                return Err(unverified());
            }
            file.sync_all()
                .map_err(|error| InstallError::io(&file_path, error))?;
        }
        directory
            .sync_all()
            .map_err(|error| InstallError::io(&path, error))?;
        self.read.reobserve(self.layout)?;
        Ok(())
    }

    fn require_complete_selection(&self) -> Result<(), InstallError> {
        if !self.selection_complete()? {
            return Err(unverified());
        }
        self.sync_launchers(self.target_runtime())?;
        self.read
            .root
            .sync_all()
            .map_err(|error| InstallError::io(self.layout.root(), error))?;
        self.read.reobserve(self.layout)?;
        Ok(())
    }

    fn finish_forward(&mut self) -> Result<bool, InstallError> {
        self.publish_forward()?;
        self.remove_completed_pending()?;
        Ok(true)
    }

    // The same descriptor-bound forward publisher serves idle completion
    // and prepared native restart. Removing Pending is a separate exact
    // idle-completion or inherited-finish boundary.
    fn publish_forward(&mut self) -> Result<(), InstallError> {
        if self.current_is_candidate() {
            // Retiring with mixed launchers or an already-restored standby
            // is not a completed forward operation. Never rewrite from it.
            self.require_complete_selection()?;
        } else {
            self.require_current_previous()?;
            // The real ordinary validation/version-only probe. A known
            // error before any effect may record failure, but stale proof
            // cannot be converted into a definite failed publication.
            self.layout.require_previous(&self.pending)?;
            if let Err(error) = validate_publication_candidate(&self.candidate) {
                self.read.reobserve(self.layout)?;
                return self.fail_forward(error);
            }
            self.read.reobserve(self.layout)?;
            let candidate = self.candidate.clone();
            self.known_failure = false;
            if let Err(error) =
                self.layout
                    .publish_stable_candidate(self.read.root, &candidate, self)
            {
                let error = match error {
                    StablePublishError::Launchers(error)
                    | StablePublishError::Standby(error)
                    | StablePublishError::Current(error) => error,
                };
                if self.known_failure {
                    return self.fail_forward(error);
                }
                return Err(error);
            }
            self.require_complete_selection()?;
        }
        Ok(())
    }

    fn restore_previous(&mut self) -> Result<(), InstallError> {
        self.intent = Intent::Restore;
        self.known_failure = false;
        if !self.selection_complete()? {
            let source = self
                .layout
                .previous_launcher_source(&self.pending)?
                .ok_or_else(unverified)?;
            if source.dir != self.previous.dir
                || source.record != self.previous.record
                || source.image_sha256 != self.previous.image_sha256
            {
                return Err(unverified());
            }
            let pending = self.pending.clone();
            self.layout
                .restore_previous_observed(self.read.root, &pending, Some(&source), self)?;
        }
        self.require_complete_selection()
    }

    fn restore_forward_failure(&mut self) -> Result<(), InstallError> {
        self.require_current_previous()?;
        self.read.reobserve(self.layout)?;
        self.known_failure = false;
        if self.read.verified.standalone != self.pending.standalone {
            // The existing ordinary current-switch failure restores standby
            // before restoring image launchers. Do not invent a mixed
            // Waiting/Retiring topology while the new standby is selected.
            if self.candidate.record.kind != RuntimeKind::Standalone
                || self.read.verified.standalone.as_deref() != Some(self.pending.candidate.as_str())
            {
                return Err(unverified());
            }
            self.intent = Intent::RestoreForwardStandby;
            let pending = self.pending.clone();
            self.layout
                .restore_standalone_observed(self.read.root, &pending, self)?;
        }
        self.restore_previous()
    }

    fn fail_forward(&mut self, error: InstallError) -> Result<(), InstallError> {
        if let Err(restore_error) = self.restore_forward_failure() {
            if self.known_failure && self.pending.phase != Phase::Booting {
                // Just as the ordinary idle publisher, a known restoration
                // write failure records the actual failure. A separate
                // later Failed recovery can resume this exact prior cut.
                self.record_failed(&restore_error, false)?;
            }
            // A live Booting rollback is not established if restoration
            // itself failed. Retain that exact Booting cut and the actual
            // error for its existing interrupted-restart recovery owner.
            return Err(restore_error);
        }
        self.record_failed(&error, true)?;
        Err(error)
    }

    fn record_failed(&mut self, error: &InstallError, restored: bool) -> Result<(), InstallError> {
        self.record_failed_reason(error.to_string(), restored)
    }

    fn record_failed_reason(&mut self, reason: String, restored: bool) -> Result<(), InstallError> {
        self.read.reobserve(self.layout)?;
        if restored {
            self.require_complete_selection()?;
        } else if !self.known_failure
            || matches!(self.pending.phase, Phase::Booting | Phase::Failed)
        {
            return Err(unverified());
        }
        let mut failed = self.pending.clone();
        failed.fail_reason(reason);
        self.write_phase_exact(failed)
    }

    fn write_phase_exact(&mut self, pending: Pending) -> Result<(), InstallError> {
        let pending_path = self.layout.root().join(PENDING);
        (self.interrupt)(PublicationCheckpoint::BeforePhaseWrite, &pending_path)?;
        self.read.reobserve(self.layout)?;
        let interrupt = std::cell::RefCell::new(&mut self.interrupt);
        let after = self.read.write_pending_exact(
            self.layout,
            &pending,
            |temporary| {
                (*interrupt.borrow_mut())(PublicationCheckpoint::BeforePhaseRename, temporary)
            },
            || (*interrupt.borrow_mut())(PublicationCheckpoint::AfterPhaseRename, &pending_path),
        )?;
        self.read = after;
        self.pending = pending;
        Ok(())
    }

    fn remove_completed_pending(&mut self) -> Result<(), InstallError> {
        self.require_complete_selection()?;
        let pending_path = self.layout.root().join(PENDING);
        (self.interrupt)(PublicationCheckpoint::BeforeRemovePending, &pending_path)?;
        self.read.reobserve(self.layout)?;
        self.require_launchers(self.target_runtime())?;
        let file = open_at(
            self.read.root,
            c"pending-install.json",
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(|_| unverified())?;
        let old = &self
            .read
            .verified
            .cut
            .pending
            .as_ref()
            .ok_or_else(unverified)?
            .identity;
        if &ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
            &pending_path,
            &file,
        )?) != old
        {
            return Err(unverified());
        }
        self.read.reobserve(self.layout)?;
        if !self.layout.remove_pending_at(self.read.root)? {
            return Err(unverified());
        }
        (self.interrupt)(PublicationCheckpoint::AfterRemovePending, &pending_path)?;
        let after = self
            .layout
            .prepare_historical_ordinary(self.read.transaction, self.read.root)?;
        if file.metadata().map_err(|_| unverified())?.nlink() != 0
            || !self
                .read
                .verified
                .cut
                .only_removed_pending(&after.verified.cut)
            || after.pending().is_some()
        {
            return Err(unverified());
        }
        Ok(())
    }
}

impl<F> StableLeafObserver for IdlePublication<'_, '_, F>
where
    F: FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
{
    fn selector_already_correct(
        &mut self,
        root: &File,
        link: &str,
        runtime: Option<&Runtime>,
    ) -> Result<bool, InstallError> {
        self.read.reobserve(self.layout)?;
        let expected = self.expected_selector(link)?;
        let actual_id = runtime.map(runtime_id).transpose()?;
        if actual_id != expected
            || owned_directory(self.layout.root(), root)? != self.read.verified.cut.root
        {
            return Err(unverified());
        }
        // Exact absence can be restored without rewriting/removing
        // anything. An unexpected present standby is not a removal target.
        let actual = self.actual_selector(link)?;
        if expected.is_none() && actual.is_some() {
            return Err(unverified());
        }
        Ok(actual == expected)
    }

    fn before_stage(&mut self, directory: &File, destination: &Path) -> Result<(), InstallError> {
        self.known_failure = false;
        (self.interrupt)(PublicationCheckpoint::BeforeStage, destination)?;
        self.read.reobserve(self.layout)?;
        if matches!(self.intent, Intent::Forward | Intent::RestoreForwardStandby) {
            self.require_current_previous()?;
        }
        let expected_directory = if destination == self.layout.root().join(layout::CURRENT) {
            if self.intent == Intent::RestoreForwardStandby
                || self.read.verified.standalone.as_deref() != self.target_standby()
            {
                return Err(unverified());
            }
            self.sync_launchers(self.target_runtime())?;
            &self.read.verified.cut.root
        } else if destination == self.layout.root().join(layout::STANDALONE) {
            let launcher = if self.intent == Intent::RestoreForwardStandby {
                &self.candidate
            } else {
                self.target_runtime()
            };
            self.sync_launchers(launcher)?;
            &self.read.verified.cut.root
        } else if self.intent != Intent::RestoreForwardStandby
            && crate::LAUNCHERS
                .iter()
                .any(|name| destination == self.layout.launcher(name))
        {
            &self.read.verified.cut.namespace.1.directory
        } else {
            return Err(unverified());
        };
        if &owned_directory(destination.parent().ok_or_else(unverified)?, directory)?
            != expected_directory
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn before_rename(&mut self, leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        leaf.sync_staged()?;
        let temporary = leaf
            .directory_path()
            .join(std::ffi::OsStr::from_bytes(leaf.temporary().to_bytes()));
        (self.interrupt)(PublicationCheckpoint::BeforeRename, &temporary)?;
        match leaf.contents() {
            StableLeafContents::Launcher(bytes) => {
                if self.intent == Intent::RestoreForwardStandby
                    || !crate::LAUNCHERS
                        .iter()
                        .any(|name| leaf.destination().to_bytes() == name.as_bytes())
                    || fs::read(self.target_runtime().binary(LAUNCHER_BINARY))
                        .map_err(|_| unverified())?
                        != bytes
                {
                    return Err(unverified());
                }
            }
            StableLeafContents::Selector(target) => {
                let link = leaf.destination().to_str().map_err(|_| unverified())?;
                let expected = self.expected_selector(link)?.ok_or_else(unverified)?;
                if target != Path::new(layout::RUNTIMES).join(expected) {
                    return Err(unverified());
                }
            }
        }
        let JournalClassification::PreparedHistorical(verified) =
            self.layout.classify_journal_with_parent(
                self.read.root,
                Some(self.read.transaction),
                Some(HistoricalStaged::Stable(leaf)),
            )?
        else {
            return Err(unverified());
        };
        if !self
            .read
            .verified
            .cut
            .only_staged_stable(&verified.cut, leaf)
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn after_rename(&mut self, leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        leaf.sync_directory()?;
        let destination = leaf
            .directory_path()
            .join(std::ffi::OsStr::from_bytes(leaf.destination().to_bytes()));
        (self.interrupt)(PublicationCheckpoint::AfterRename, &destination)?;
        let installed = leaf.observe_installed()?;
        let after = self
            .layout
            .prepare_historical_ordinary(self.read.transaction, self.read.root)?;
        let expected = match leaf.contents() {
            StableLeafContents::Launcher(_) => self.target_current(),
            StableLeafContents::Selector(_) => self
                .expected_selector(leaf.destination().to_str().map_err(|_| unverified())?)?
                .ok_or_else(unverified)?,
        };
        if !self.read.verified.cut.only_published_stable(
            &after.verified.cut,
            leaf,
            &installed,
            expected,
        ) || after.pending() != Some(&self.pending)
        {
            return Err(unverified());
        }
        self.read = after;
        Ok(())
    }

    fn write_failed(&mut self, directory: &File, destination: &Path, evidence: StableWriteFailure) {
        self.known_failure = false;
        let observe = || -> Result<PreparedHistoricalOrdinary<'_>, InstallError> {
            if matches!(evidence, StableWriteFailure::RemovedOwnPrivateLeaf) {
                directory.sync_all().map_err(|_| unverified())?;
            }
            let after = self
                .layout
                .prepare_historical_ordinary(self.read.transaction, self.read.root)?;
            let launcher = crate::LAUNCHERS
                .iter()
                .any(|name| destination == self.layout.launcher(name));
            let parent = destination.parent().ok_or_else(unverified)?;
            let expected = if launcher {
                &after.verified.cut.namespace.1.directory
            } else {
                &after.verified.cut.root
            };
            let exact = match evidence {
                StableWriteFailure::NoPrivateLeaf => self.read.verified.cut == after.verified.cut,
                StableWriteFailure::RemovedOwnPrivateLeaf => self
                    .read
                    .verified
                    .cut
                    .only_cleaned_private_stable(&after.verified.cut, launcher),
            };
            if !exact
                || &owned_directory(parent, directory)? != expected
                || after.pending() != Some(&self.pending)
            {
                return Err(unverified());
            }
            Ok(after)
        };
        if let Ok(after) = observe() {
            self.read = after;
            self.known_failure = true;
        }
    }
}
