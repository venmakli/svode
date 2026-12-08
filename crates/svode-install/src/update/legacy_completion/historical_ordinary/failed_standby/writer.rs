//! Dedicated Failed standby adjustment owner. The same native journal and
//! stable selector writers perform every actual effect. Recovery accepts only
//! an exact previously recorded native stage or its same-inode rename.

use super::*;
use crate::host_inspection::HistoricalStandbyTemporary;
use crate::layout::{StableLeafObserver, StagedStableLeaf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum FailedStandbyCheckpoint {
    BeforeIntentWrite,
    BeforeIntentRename,
    AfterIntentRename,
    BeforeStage,
    BeforeStageBinding,
    BeforeBindingWrite,
    BeforeBindingRename,
    AfterBindingRename,
    BeforeSelectorRename,
    AfterSelectorRename,
    BeforeStableWrite,
    BeforeStableRename,
    AfterStableRename,
}

#[derive(Clone, Copy)]
enum AdjustmentJournalStep {
    Intent,
    Staged,
    Stable,
}

impl AdjustmentJournalStep {
    fn checkpoints(self) -> [FailedStandbyCheckpoint; 3] {
        use FailedStandbyCheckpoint::*;
        match self {
            Self::Intent => [BeforeIntentWrite, BeforeIntentRename, AfterIntentRename],
            Self::Staged => [BeforeBindingWrite, BeforeBindingRename, AfterBindingRename],
            Self::Stable => [BeforeStableWrite, BeforeStableRename, AfterStableRename],
        }
    }
}

#[allow(
    dead_code,
    reason = "prepared historical adjustment; serving remains disabled"
)]
impl<'a> PreparedHistoricalStandaloneCandidate<'a> {
    /// Consume the already-authored immutable inactive archive under the
    /// same native parent/root. No public ID or separate selector writer.
    pub(in crate::update) fn publish_failed_inactive_standby(
        self,
        layout: &Layout,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.publish_failed_inactive_standby_with(layout, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn publish_failed_inactive_standby_with_interruption(
        self,
        layout: &Layout,
        interrupt: impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.publish_failed_inactive_standby_with(layout, interrupt)
    }

    fn publish_failed_inactive_standby_with(
        self,
        layout: &Layout,
        mut interrupt: impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.recheck(layout)?;
        let Self {
            observation: read,
            authored,
            source,
        } = self;
        let Some(candidate) = authored else {
            read.require_recovered_failed_base(layout)?;
            if read.standalone().is_some() {
                return Err(unverified());
            }
            // Ordinary Desktop/no-standby is a no-op even while retaining
            // its exact recovered Failed and original error.
            return Ok(None);
        };
        let adjustment = read.build_failed_standby_intent(layout, &candidate)?;
        let read = read.write_failed_adjustment(
            layout,
            adjustment,
            AdjustmentJournalStep::Intent,
            None,
            Some(&source),
            &mut interrupt,
        )?;
        if read.failed_standby_cut() != Some(FailedStandbyCut::Intent) {
            return Err(unverified());
        }
        let root = read.root;
        let mut publisher = AdjustmentPublication {
            layout,
            read,
            target: runtime_id(&candidate)?,
            source: Some(&source),
            retained_stage: false,
            interrupt: &mut interrupt,
        };
        layout.switch_observed(root, layout::STANDALONE, &candidate, &mut publisher)?;
        publisher.finish().map(Some)
    }
}

#[allow(
    dead_code,
    reason = "prepared historical adjustment; serving remains disabled"
)]
impl<'a> PreparedHistoricalOrdinary<'a> {
    /// Recover only an already durable exact adjustment. Intent/recorded
    /// absent stage aborts to the old stable selector, a recorded present
    /// stage resumes that same native symlink, and an exact renamed leaf
    /// commits without another rename. No vanished archive is needed to
    /// identify the already-copied immutable generation.
    pub(in crate::update) fn recover_failed_standby_adjustment(
        self,
        layout: &Layout,
    ) -> Result<Self, InstallError> {
        self.recover_failed_standby_adjustment_with(layout, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn recover_failed_standby_adjustment_with_interruption(
        self,
        layout: &Layout,
        interrupt: impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        self.recover_failed_standby_adjustment_with(layout, interrupt)
    }

    fn recover_failed_standby_adjustment_with(
        self,
        layout: &Layout,
        mut interrupt: impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        let read = self.reobserve(layout)?;
        match read.failed_standby_cut().ok_or_else(update_changed)? {
            FailedStandbyCut::Stable => Ok(read),
            FailedStandbyCut::Intent
            | FailedStandbyCut::StagedAbsent
            | FailedStandbyCut::Renamed => read.commit_failed_standby(layout, None, &mut interrupt),
            FailedStandbyCut::BorrowedStage => Err(unverified()), // never returned by a fresh durable read
            FailedStandbyCut::Staged => {
                let adjustment = read.failed_adjustment()?.clone();
                let HistoricalStandbyState::Staged { to, temporary, .. } = adjustment.state else {
                    return Err(unverified());
                };
                let candidate = read.runtime(&to.id).cloned().ok_or_else(unverified)?;
                let root = read.root;
                let mut publisher = AdjustmentPublication {
                    layout,
                    read,
                    target: &to.id,
                    source: None,
                    retained_stage: true,
                    interrupt: &mut interrupt,
                };
                layout.resume_standby_switch_observed(
                    root,
                    &candidate,
                    &temporary.name,
                    &temporary.selector,
                    &mut publisher,
                )?;
                publisher.finish()
            }
        }
    }

    fn failed_adjustment(&self) -> Result<&HistoricalStandbyAdjustment, InstallError> {
        self.pending()
            .and_then(|pending| pending.historical_standby_adjustment.as_deref())
            .ok_or_else(unverified)
    }

    fn write_failed_adjustment(
        &self,
        layout: &Layout,
        mut adjustment: HistoricalStandbyAdjustment,
        step: AdjustmentJournalStep,
        stable: Option<&StagedStableLeaf<'_>>,
        source: Option<&PreparedImageSource>,
        interrupt: &mut impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        // Clone the exact original Failed body; the reserved field alone
        // may change. Canonical digest excludes only this field.
        let mut pending = self.pending().cloned().ok_or_else(unverified)?;
        adjustment.digest = adjustment.calculate_digest(&pending)?;
        adjustment.validate(&pending)?;
        pending.historical_standby_adjustment = Some(Box::new(adjustment));
        let path = layout.root().join(PENDING);
        let [before_write, before_rename, after_rename] = step.checkpoints();
        interrupt(before_write, &path)?;
        verify_source(source)?;
        let interrupt = std::cell::RefCell::new(interrupt);
        self.write_pending_owner_checked(
            layout,
            &pending,
            stable,
            |temporary| {
                (*interrupt.borrow_mut())(before_rename, temporary)?;
                verify_source(source)
            },
            || {
                (*interrupt.borrow_mut())(after_rename, &path)?;
                verify_source(source)
            },
        )
    }

    fn commit_failed_standby(
        &self,
        layout: &Layout,
        source: Option<&PreparedImageSource>,
        interrupt: &mut impl FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Self, InstallError> {
        self.reobserve(layout)?;
        let mut adjustment = self.failed_adjustment()?.clone();
        let selected = match (&adjustment.state, self.failed_standby_cut()) {
            (HistoricalStandbyState::Intent { from, .. }, Some(FailedStandbyCut::Intent))
            | (HistoricalStandbyState::Staged { from, .. }, Some(FailedStandbyCut::StagedAbsent)) => {
                from.clone()
            }
            (HistoricalStandbyState::Staged { to, .. }, Some(FailedStandbyCut::Renamed)) => {
                HistoricalStandbySelection {
                    runtime: to.clone(),
                    selector: self
                        .verified
                        .cut
                        .standalone
                        .as_ref()
                        .ok_or_else(unverified)?
                        .identity
                        .clone(),
                }
            }
            _ => return Err(unverified()),
        };
        adjustment.state = HistoricalStandbyState::Stable { selected };
        let committed = self.write_failed_adjustment(
            layout,
            adjustment,
            AdjustmentJournalStep::Stable,
            None,
            source,
            interrupt,
        )?;
        if committed.failed_standby_cut() != Some(FailedStandbyCut::Stable) {
            return Err(unverified());
        }
        Ok(committed)
    }
}

fn verify_source(source: Option<&PreparedImageSource>) -> Result<(), InstallError> {
    source.map_or(Ok(()), PreparedImageSource::verify)
}

struct AdjustmentPublication<'cut, 'operation, F> {
    layout: &'operation Layout,
    read: PreparedHistoricalOrdinary<'cut>,
    target: &'operation str,
    source: Option<&'operation PreparedImageSource>,
    retained_stage: bool,
    interrupt: &'operation mut F,
}

impl<'cut, F: FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>>
    AdjustmentPublication<'cut, '_, F>
{
    fn finish(self) -> Result<PreparedHistoricalOrdinary<'cut>, InstallError> {
        if self.read.failed_standby_cut() != Some(FailedStandbyCut::Renamed) {
            return Err(unverified());
        }
        self.read
            .commit_failed_standby(self.layout, self.source, self.interrupt)
    }

    fn require_bound_stage(&self, leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        if self.read.failed_standby_cut() != Some(FailedStandbyCut::Staged)
            || self
                .read
                .observe_borrowed_adjustment_stage(self.layout, leaf)?
                .verified
                .cut
                != self.read.verified.cut
        {
            return Err(unverified());
        }
        Ok(())
    }
}

impl<F: FnMut(FailedStandbyCheckpoint, &Path) -> Result<(), InstallError>> StableLeafObserver
    for AdjustmentPublication<'_, '_, F>
{
    fn retain_private_leaf_on_error(&self) -> bool {
        self.retained_stage
    }

    fn before_stage(&mut self, directory: &File, destination: &Path) -> Result<(), InstallError> {
        (self.interrupt)(FailedStandbyCheckpoint::BeforeStage, destination)?;
        verify_source(self.source)?;
        self.read.reobserve(self.layout)?;
        if self.read.failed_standby_cut() != Some(FailedStandbyCut::Intent)
            || destination != self.layout.root().join(layout::STANDALONE)
            || owned_directory(self.layout.root(), directory)? != self.read.verified.cut.root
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
        if leaf.destination().to_bytes() != layout::STANDALONE.as_bytes() {
            return Err(unverified());
        }
        require_staged_selector(leaf, self.target)?;
        if self.read.failed_standby_cut() == Some(FailedStandbyCut::Intent) {
            (self.interrupt)(FailedStandbyCheckpoint::BeforeStageBinding, &temporary)?;
            verify_source(self.source)?;
            let staged = self
                .read
                .observe_borrowed_adjustment_stage(self.layout, leaf)?;
            if staged.failed_standby_cut() != Some(FailedStandbyCut::BorrowedStage)
                || !self.read.verified.cut.only_added_adjustment_stage(
                    &staged.verified.cut,
                    leaf,
                    self.target,
                )
            {
                return Err(unverified());
            }
            let mut adjustment = staged.failed_adjustment()?.clone();
            let HistoricalStandbyState::Intent { from, to } = adjustment.state else {
                return Err(unverified());
            };
            adjustment.state = HistoricalStandbyState::Staged {
                from,
                to,
                temporary: HistoricalStandbyTemporary {
                    name: leaf
                        .temporary()
                        .to_str()
                        .map_err(|_| unverified())?
                        .to_owned(),
                    selector: leaf.identity().clone(),
                },
            };
            self.read = staged.write_failed_adjustment(
                self.layout,
                adjustment,
                AdjustmentJournalStep::Staged,
                Some(leaf),
                self.source,
                self.interrupt,
            )?;
            // The shared journal owner returned exact durable staged
            // readback, including the actual held native descriptor. A
            // later unknown observation must not clean this bound stage.
            self.retained_stage = true;
            self.require_bound_stage(leaf)?;
        }
        (self.interrupt)(FailedStandbyCheckpoint::BeforeSelectorRename, &temporary)?;
        verify_source(self.source)?;
        self.require_bound_stage(leaf)
    }

    fn after_rename(&mut self, leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        leaf.sync_directory()?;
        let destination = leaf
            .directory_path()
            .join(std::ffi::OsStr::from_bytes(leaf.destination().to_bytes()));
        (self.interrupt)(FailedStandbyCheckpoint::AfterSelectorRename, &destination)?;
        verify_source(self.source)?;
        let installed = leaf.observe_installed()?;
        let read = self
            .layout
            .prepare_historical_ordinary(self.read.transaction, self.read.root)?;
        if read.failed_standby_cut() != Some(FailedStandbyCut::Renamed)
            || !self.read.verified.cut.only_renamed_adjustment_stage(
                &read.verified.cut,
                leaf,
                &installed,
                self.target,
            )
        {
            return Err(unverified());
        }
        self.read = read;
        Ok(())
    }
}
