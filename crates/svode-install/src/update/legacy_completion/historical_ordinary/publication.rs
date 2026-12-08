//! Prepared Desktop Waiting publication through the existing ordinary
//! stable writer under the ordinary idle lease. No serving or recovery
//! of other phases is enabled here.

use super::*;
use crate::layout::{StableLeafContents, StableLeafObserver, StagedStableLeaf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum PublicationCheckpoint {
    BeforeStage,
    BeforeRename,
    AfterRename,
    BeforeRemovePending,
    AfterRemovePending,
}

impl PreparedHistoricalOrdinary<'_> {
    #[allow(
        dead_code,
        reason = "prepared idle publication; serving remains disabled"
    )]
    pub(in crate::update) fn publish_waiting_desktop(
        self,
        layout: &Layout,
    ) -> Result<bool, InstallError> {
        self.publish_waiting_desktop_with(layout, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn publish_waiting_desktop_with_interruption(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<bool, InstallError> {
        self.publish_waiting_desktop_with(layout, interrupt)
    }

    fn publish_waiting_desktop_with(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<bool, InstallError> {
        self.reobserve(layout)?;
        let Some(pending) = self.pending().cloned() else {
            // No remaining operation (including a retry after a completed
            // removal) has no new publication effect.
            return Ok(false);
        };
        if pending.phase != Phase::Waiting {
            return Err(update_in_progress());
        }
        let candidate = self
            .runtime(&pending.candidate)
            .filter(|candidate| candidate.record.kind == RuntimeKind::Desktop)
            .cloned()
            .ok_or_else(update_in_progress)?;
        if !self.incomplete_stages().is_empty() {
            return Err(update_in_progress());
        }
        let Some(idle) = layout.try_idle_installation()? else {
            self.reobserve(layout)?;
            return Ok(false);
        };
        // The ordinary idle owner must hold the very same physical root
        // generation as the original transaction-borrowed observation.
        let read = layout.prepare_historical_ordinary(self.transaction, &idle)?;
        if read.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        let mut publisher = IdlePublication {
            layout,
            read,
            pending,
            candidate,
            interrupt,
        };
        if !publisher.current_is_candidate() {
            // Preserve the ordinary publisher's validation and bounded
            // version-only probe; never start a serving runtime here.
            layout.require_previous(&publisher.pending)?;
            validate_publication_candidate(&publisher.candidate)?;
            publisher.read.reobserve(layout)?;
            let candidate = publisher.candidate.clone();
            layout
                .publish_stable_candidate(&idle, &candidate, &mut publisher)
                .map_err(|error| match error {
                    StablePublishError::Launchers(error)
                    | StablePublishError::Standby(error)
                    | StablePublishError::Current(error) => error,
                })?;
        }
        // If the current pointer already names this candidate and both
        // stable launchers match it, an interrupted ordinary publication
        // has completed the selection. Do not publish or probe twice.
        publisher.finish_waiting()?;
        Ok(true)
    }
}

struct IdlePublication<'layout, 'cut, F> {
    layout: &'layout Layout,
    read: PreparedHistoricalOrdinary<'cut>,
    pending: Pending,
    candidate: Runtime,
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

    fn require_candidate_launchers(&self) -> Result<(), InstallError> {
        let observed = crate::legacy_retirement::verify_historical_launcher_pair(
            self.layout,
            self.read.root,
            &[&self.candidate],
            None,
        )?;
        if observed != self.read.verified.cut.namespace.1 {
            return Err(unverified());
        }
        Ok(())
    }

    // Previously completed leaves may have survived interruption before a
    // directory barrier. Synchronize the exact already-installed files,
    // never rewrite them just to manufacture a new publication occurrence.
    fn sync_candidate_launchers(&self) -> Result<(), InstallError> {
        self.require_candidate_launchers()?;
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

    fn finish_waiting(&mut self) -> Result<(), InstallError> {
        if !self.current_is_candidate() || self.read.pending() != Some(&self.pending) {
            return Err(unverified());
        }
        self.read.reobserve(self.layout)?;
        self.sync_candidate_launchers()?;
        self.read
            .root
            .sync_all()
            .map_err(|error| InstallError::io(self.layout.root(), error))?;
        let pending_path = self.layout.root().join(PENDING);
        (self.interrupt)(PublicationCheckpoint::BeforeRemovePending, &pending_path)?;
        self.read.reobserve(self.layout)?;
        self.require_candidate_launchers()?;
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
    fn before_stage(&mut self, directory: &File, destination: &Path) -> Result<(), InstallError> {
        (self.interrupt)(PublicationCheckpoint::BeforeStage, destination)?;
        self.read.reobserve(self.layout)?;
        self.require_current_previous()?;
        let expected_directory = if destination == self.layout.root().join(layout::CURRENT) {
            self.sync_candidate_launchers()?;
            &self.read.verified.cut.root
        } else if crate::LAUNCHERS
            .iter()
            .any(|name| destination == self.layout.launcher(name))
        {
            &self.read.verified.cut.namespace.1.directory
        } else {
            return Err(unverified());
        };
        // The actual writer's directory must be that exact observed
        // generation even before it creates its private temporary leaf.
        let path = destination.parent().ok_or_else(unverified)?;
        if &owned_directory(path, directory)? != expected_directory {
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
        // Neither the caller nor the writer's logical-name string can
        // select publication contents. Compare with the exact candidate.
        match leaf.contents() {
            StableLeafContents::Launcher(bytes) => {
                if !crate::LAUNCHERS
                    .iter()
                    .any(|name| leaf.destination().to_bytes() == name.as_bytes())
                    || fs::read(self.candidate.binary(LAUNCHER_BINARY)).map_err(|_| unverified())?
                        != bytes
                {
                    return Err(unverified());
                }
            }
            StableLeafContents::Selector(target) => {
                if leaf.destination() != c"current"
                    || target != Path::new(layout::RUNTIMES).join(&self.pending.candidate)
                {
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
        if !self.read.verified.cut.only_published_stable(
            &after.verified.cut,
            leaf,
            &installed,
            &self.pending.candidate,
        ) || after.pending() != Some(&self.pending)
        {
            return Err(unverified());
        }
        self.read = after;
        Ok(())
    }
}
