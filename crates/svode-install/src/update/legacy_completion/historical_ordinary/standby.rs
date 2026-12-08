//! Inactive Standalone update under the exact Desktop-owned historical cut.
//! The existing native stable selector writer owns the only rename.

use super::publication::PublicationCheckpoint;
use super::*;
use crate::layout::{StableLeafObserver, StagedStableLeaf};

#[allow(
    dead_code,
    reason = "prepared standby update; serving remains disabled"
)]
impl<'a> PreparedHistoricalStandaloneCandidate<'a> {
    /// Unlike active Standalone publication, an inactive update does not
    /// retire its Desktop owner or require the idle root lease. Consume
    /// only the exact no-Pending archive author under its same borrowed
    /// transaction/root, keeping every other stable leaf untouched.
    pub(in crate::update) fn publish_inactive_standby(
        self,
        layout: &Layout,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.publish_inactive_standby_with(layout, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(in crate::update) fn publish_inactive_standby_with_interruption(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.publish_inactive_standby_with(layout, interrupt)
    }

    fn publish_inactive_standby_with(
        self,
        layout: &Layout,
        interrupt: impl FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.recheck(layout)?;
        let Self {
            observation: read,
            authored,
            source,
        } = self;
        if read.current().record.kind != RuntimeKind::Desktop {
            return Err(update_changed());
        }
        // Failed-compatible standby mutation has a separate durable
        // reference/recovery contract. Never infer it from no-Pending.
        if read.pending().is_some() {
            return Err(update_in_progress());
        }
        let candidate = match (read.standalone(), authored) {
            (None, None) => return Ok(None), // ordinary Desktop/no-standby no-op
            (Some(old), Some(candidate)) if old.dir != candidate.dir => candidate,
            _ => return Err(unverified()),
        };
        let root = read.root;
        let mut publisher = StandbyPublication {
            layout,
            read,
            source,
            target: runtime_id(&candidate)?,
            interrupt,
        };
        layout.switch_observed(root, layout::STANDALONE, &candidate, &mut publisher)?;
        Ok(Some(publisher.read))
    }
}

struct StandbyPublication<'a, 'b, F> {
    layout: &'b Layout,
    read: PreparedHistoricalOrdinary<'a>,
    source: PreparedImageSource,
    target: &'b str,
    interrupt: F,
}

impl<F: FnMut(PublicationCheckpoint, &Path) -> Result<(), InstallError>> StableLeafObserver
    for StandbyPublication<'_, '_, F>
{
    fn before_stage(&mut self, directory: &File, destination: &Path) -> Result<(), InstallError> {
        (self.interrupt)(PublicationCheckpoint::BeforeStage, destination)?;
        self.read.reobserve(self.layout)?;
        self.source.verify()?;
        self.read.reobserve(self.layout)?;
        if destination != self.layout.root().join(layout::STANDALONE)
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
        (self.interrupt)(PublicationCheckpoint::BeforeRename, &temporary)?;
        self.source.verify()?;
        if leaf.destination().to_bytes() != layout::STANDALONE.as_bytes() {
            return Err(unverified());
        }
        require_staged_selector(leaf, self.target)?;
        self.read.require_staged_stable(self.layout, leaf)
    }

    fn after_rename(&mut self, leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        leaf.sync_directory()?;
        let destination = leaf
            .directory_path()
            .join(std::ffi::OsStr::from_bytes(leaf.destination().to_bytes()));
        (self.interrupt)(PublicationCheckpoint::AfterRename, &destination)?;
        self.source.verify()?;
        if leaf.destination().to_bytes() != layout::STANDALONE.as_bytes() {
            return Err(unverified());
        }
        require_staged_selector(leaf, self.target)?;
        self.read = self
            .read
            .observe_published_stable(self.layout, leaf, self.target, None)?;
        Ok(())
    }
}
