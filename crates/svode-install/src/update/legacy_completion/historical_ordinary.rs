//! Ordinary topology of an explicitly authorized historical receipt.
//! The existing journal classifier is the only entry to this observation;
//! only its transaction-borrowed reader can prepare an unselected image.

use super::*;
use crate::ObservedEntry;
use crate::legacy_permissions::observe_journal;
use crate::ownership::{
    StandaloneArchive, create_desktop_runtime, desktop_matches, desktop_record,
    require_archive_owner,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod failed_standby;
mod gc_inventory;
#[cfg(test)]
pub(in crate::update) use gc_inventory::HistoricalGcCandidate;
mod inherited_origin;
pub use inherited_origin::PreparedHistoricalInheritedOrigin;
mod publication;
mod reservation;
mod standby;
#[cfg(test)]
pub(in crate::update) use failed_standby::FailedStandbyCheckpoint;
pub(in crate::update) use failed_standby::FailedStandbyCut;
#[cfg(test)]
pub(in crate::update) use publication::{PublicationCheckpoint, RestartTransferCheckpoint};
#[cfg(test)]
pub(in crate::update) use reservation::ReservationCheckpoint;

/// Verified data in the classifier, not admission: e.g. an unlocked launcher
/// can classify this shape only to refuse it.
pub(in crate::update) struct VerifiedHistorical {
    lineage: String,
    pending: Option<Pending>,
    current: String,
    standalone: Option<String>,
    runtimes: BTreeMap<String, Runtime>,
    incomplete: BTreeSet<String>,
    adjustment: Option<FailedStandbyCut>,
    cut: HistoricalCut,
}

impl VerifiedHistorical {
    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// Private observation for the existing update owner holding its transaction.
/// Neither a durable grant nor authority to serve. The owner must re-observe
/// under the same locks before each later lifecycle boundary.
#[allow(
    dead_code,
    reason = "prepared history; ordinary publication and serving remain disabled"
)]
pub(in crate::update) struct PreparedHistoricalOrdinary<'a> {
    transaction: &'a File,
    root: &'a File,
    verified: Box<VerifiedHistorical>,
}

#[allow(
    dead_code,
    reason = "prepared history; ordinary publication and serving remain disabled"
)]
impl<'a> PreparedHistoricalOrdinary<'a> {
    pub(in crate::update) fn lineage(&self) -> &str {
        &self.verified.lineage
    }

    pub(in crate::update) fn pending(&self) -> Option<&Pending> {
        self.verified.pending.as_ref()
    }

    pub(in crate::update) fn current(&self) -> &Runtime {
        &self.verified.runtimes[&self.verified.current]
    }

    pub(in crate::update) fn standalone(&self) -> Option<&Runtime> {
        self.verified
            .standalone
            .as_ref()
            .map(|id| &self.verified.runtimes[id])
    }

    pub(in crate::update) fn runtime(&self, id: &str) -> Option<&Runtime> {
        self.verified.runtimes.get(id)
    }

    pub(in crate::update) fn incomplete_stages(&self) -> &BTreeSet<String> {
        &self.verified.incomplete
    }

    /// Read-only classification of the reserved adjustment. It never
    /// grants the generic update/rollback/GC owners mutation authority.
    pub(in crate::update) fn failed_standby_cut(&self) -> Option<FailedStandbyCut> {
        self.verified.adjustment
    }

    pub(in crate::update) fn effective_pending_standby(&self) -> Option<&str> {
        self.pending()?;
        if self.verified.adjustment.is_some() {
            self.verified.standalone.as_deref()
        } else {
            self.pending()?.standalone.as_deref()
        }
    }

    /// Every original Pending reference remains evidence. An adjustment
    /// adds its effective target or in-progress from/to references, never
    /// substitutes them for the original failed candidate or old standby.
    pub(in crate::update) fn retained_pending_runtime_ids(&self) -> BTreeSet<&str> {
        let Some(pending) = self.pending() else {
            return BTreeSet::new();
        };
        let mut ids = BTreeSet::from([pending.candidate.as_str()]);
        ids.extend(pending.previous.as_deref());
        ids.extend(pending.standalone.as_deref());
        if let Some(adjustment) = &pending.historical_standby_adjustment {
            use crate::host_inspection::HistoricalStandbyState as State;
            match &adjustment.state {
                State::Stable { selected } => {
                    ids.insert(selected.runtime.id.as_str());
                }
                State::Intent { from, to } | State::Staged { from, to, .. } => {
                    ids.insert(from.runtime.id.as_str());
                    ids.insert(to.id.as_str());
                }
            }
        }
        ids
    }

    fn require_settled_failed_standby_adjustment(&self) -> Result<(), InstallError> {
        if self
            .verified
            .adjustment
            .is_some_and(|cut| cut != FailedStandbyCut::Stable)
        {
            return Err(update_in_progress());
        }
        Ok(())
    }

    fn require_no_failed_standby_adjustment(&self) -> Result<(), InstallError> {
        if self.verified.adjustment.is_some() {
            return Err(update_in_progress());
        }
        Ok(())
    }

    // The existing Desktop author may copy an immutable generation while
    // Work holds a shared root lease. Borrow the same parent transaction
    // and root descriptor; neither upgrade nor acquire any root lease.
    pub(in crate::update) fn author_desktop_candidate(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.author_desktop_candidate_with(layout, desktop, |_| ())
    }

    #[cfg(test)]
    pub(in crate::update) fn author_desktop_candidate_with_interruption(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.author_desktop_candidate_with(layout, desktop, after_copy)
    }

    fn author_desktop_candidate_with(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.reobserve(layout)?;
        self.require_settled_failed_standby_adjustment()?;
        if self
            .pending()
            .is_some_and(|pending| matches!(pending.phase, Phase::Retiring | Phase::Booting))
        {
            // Recovery, including any selector/launcher rollback, belongs
            // to the existing ordinary writer in the next slice.
            return Err(update_in_progress());
        }
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(unverified());
        }
        layout::check_source(desktop.binaries, desktop.payload)?;
        let image = desktop.immutable_image_sha256()?;
        let source = PreparedImageSource {
            binaries: desktop.binaries.to_owned(),
            payload: desktop.payload.to_owned(),
            image: image.clone(),
            kind: RuntimeKind::Desktop,
        };
        let record = desktop_record(desktop, Some(self.lineage().to_owned()));
        let pending = self
            .pending()
            .and_then(applicable_pending)
            .map(|pending| self.runtime(&pending.candidate).ok_or_else(unverified))
            .transpose()?;
        self.reobserve(layout)?;
        if desktop_matches(self.current(), &record, Some(&image))
            && pending.is_none_or(|runtime| runtime.record.kind != RuntimeKind::Desktop)
        {
            source.verify()?;
            return Ok(PreparedHistoricalDesktopCandidate {
                observation: self.reobserve(layout)?,
                authored: None,
                source,
            });
        }
        require_newer_than(
            desktop.version,
            &parse_version(desktop.version)?,
            RuntimeKind::Desktop,
            [Some(self.current()), self.standalone(), pending],
        )?;
        let (observation, candidate) = self.author_immutable_candidate(
            layout,
            &source,
            &record,
            || {
                create_desktop_runtime(
                    layout,
                    desktop,
                    &record,
                    Some(&image),
                    layout::RuntimeDirectoryMode::Owned,
                )
            },
            after_copy,
        )?;
        Ok(PreparedHistoricalDesktopCandidate {
            observation,
            authored: Some(candidate),
            source,
        })
    }

    /// Prepare a local unpacked Standalone archive only. Delivered offers
    /// still use the existing consent/owner gate and cannot borrow this
    /// private historical observation as delivery authorization.
    pub(in crate::update) fn author_standalone_candidate(
        self,
        layout: &Layout,
        archive: &Path,
        version: &str,
    ) -> Result<PreparedHistoricalStandaloneCandidate<'a>, InstallError> {
        self.author_standalone_candidate_with(layout, archive, version, |_| ())
    }

    #[cfg(test)]
    pub(in crate::update) fn author_standalone_candidate_with_interruption(
        self,
        layout: &Layout,
        archive: &Path,
        version: &str,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalStandaloneCandidate<'a>, InstallError> {
        self.author_standalone_candidate_with(layout, archive, version, after_copy)
    }

    fn author_standalone_candidate_with(
        self,
        layout: &Layout,
        archive: &Path,
        version: &str,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalStandaloneCandidate<'a>, InstallError> {
        self.reobserve(layout)?;
        self.require_settled_failed_standby_adjustment()?;
        layout.check_not_project()?;
        if !archive.is_absolute() {
            return Err(unverified());
        }
        let archive = StandaloneArchive::open(archive, version)?;
        if self
            .pending()
            .is_some_and(|pending| matches!(pending.phase, Phase::Retiring | Phase::Booting))
        {
            // The existing restart owner must recover before changing an
            // installed candidate or standby; this author is read/copy only.
            return Err(update_in_progress());
        }
        let pending = self
            .pending()
            .and_then(applicable_pending)
            .map(|pending| self.runtime(&pending.candidate).ok_or_else(unverified))
            .transpose()?;
        // The exact historical cut already verifies the active image.
        // Never treat an extra fallible executable lookup as evidence that
        // Desktop no longer owns the copied runtime.
        let desktop =
            (self.current().record.kind == RuntimeKind::Desktop).then_some(self.current());
        require_archive_owner(false, desktop, || {
            Ok(pending.is_some_and(|runtime| runtime.record.kind == RuntimeKind::Desktop))
        })?;
        require_newer_than(
            version,
            &parse_version(version)?,
            RuntimeKind::Standalone,
            [Some(self.current()), self.standalone(), pending],
        )?;
        if desktop.is_some() {
            require_standby_change(self.pending())?;
        }
        let record = archive.record(Some(self.lineage().to_owned()));
        let image = crate::image::digest(&archive.binaries, &archive.payload)?;
        let source = PreparedImageSource {
            binaries: archive.binaries.clone(),
            payload: archive.payload.clone(),
            image,
            kind: RuntimeKind::Standalone,
        };
        if desktop.is_some() && self.standalone().is_none() {
            // The existing local installer does not create a hidden standby
            // here. Stable launchers are already verified, not rewritten.
            source.verify()?;
            return Ok(PreparedHistoricalStandaloneCandidate {
                observation: self.reobserve(layout)?,
                authored: None,
                source,
            });
        }
        self.reobserve(layout)?;
        let (observation, candidate) = self.author_immutable_candidate(
            layout,
            &source,
            &record,
            || {
                archive.create(
                    layout,
                    &record,
                    Some(&source.image),
                    layout::RuntimeDirectoryMode::Owned,
                )
            },
            after_copy,
        )?;
        Ok(PreparedHistoricalStandaloneCandidate {
            observation,
            authored: Some(candidate),
            source,
        })
    }

    /// Common immutable generation author, for both Desktop and Standalone.
    /// Only the typed historical observation can supply the lineage and
    /// admit the new physical runtime directory to its exact cut.
    fn author_immutable_candidate(
        self,
        layout: &Layout,
        source: &PreparedImageSource,
        record: &RuntimeRecord,
        create: impl FnOnce() -> Result<Runtime, InstallError>,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<(PreparedHistoricalOrdinary<'a>, Runtime), InstallError> {
        let runtime_parent_path = layout.root().join(layout::RUNTIMES);
        let runtime_parent =
            open_optional_directory(self.root, c"runtimes")?.ok_or_else(unverified)?;
        if owned_directory(&runtime_parent_path, &runtime_parent)? != self.verified.cut.runtimes {
            return Err(unverified());
        }
        let candidate = create()?;
        // The image and its exact record are never selected here. An
        // unknown post-copy result leaves any generation unselected, not
        // adopted, removed, or assumed to be safe to serve.
        crate::image::sync_unpublished_candidate(&candidate.dir)?;
        runtime_parent
            .sync_all()
            .map_err(|error| InstallError::io(&runtime_parent_path, error))?;
        layout::verify_unpublished_image(&candidate, record, &source.image)?;
        let physical = crate::legacy_retirement::historical_tree_fingerprint(&candidate.dir)?;
        after_copy(&candidate);
        source.verify()?;
        let observation = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        let id = runtime_id(&candidate)?;
        if owned_directory(&runtime_parent_path, &runtime_parent)?
            != observation.verified.cut.runtimes
            || !self
                .verified
                .cut
                .only_added_candidate(&observation.verified.cut, id, &physical)
            || observation.runtime(id).is_none_or(|runtime| {
                runtime.dir != candidate.dir
                    || runtime.record != candidate.record
                    || runtime.image_sha256 != candidate.image_sha256
            })
        {
            return Err(unverified());
        }
        Ok((observation, candidate))
    }

    fn reobserve(&self, layout: &Layout) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        let observation = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        if observation.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        Ok(observation)
    }
}

struct PreparedImageSource {
    binaries: PathBuf,
    payload: PathBuf,
    image: String,
    kind: RuntimeKind,
}

impl PreparedImageSource {
    fn verify(&self) -> Result<(), InstallError> {
        layout::check_source(&self.binaries, &self.payload)?;
        if crate::image::digest(&self.binaries, &self.payload)? != self.image {
            return Err(InstallError::new(
                "INSTALL_IMAGE_CHANGED",
                match self.kind {
                    RuntimeKind::Desktop => "The prepared Desktop source image changed",
                    RuntimeKind::Standalone => "The prepared Standalone source image changed",
                },
            ));
        }
        Ok(())
    }
}

/// The exact post-authoring read stays borrowed from the existing
/// transaction. A subsequent writer must re-observe before any mutation.
#[allow(
    dead_code,
    reason = "prepared candidate; ordinary publication and serving remain disabled"
)]
pub(in crate::update) struct PreparedHistoricalDesktopCandidate<'a> {
    observation: PreparedHistoricalOrdinary<'a>,
    authored: Option<Runtime>,
    source: PreparedImageSource,
}

#[allow(
    dead_code,
    reason = "prepared candidate; ordinary publication and serving remain disabled"
)]
impl<'a> PreparedHistoricalDesktopCandidate<'a> {
    pub(in crate::update) fn observation(&self) -> &PreparedHistoricalOrdinary<'a> {
        &self.observation
    }

    pub(in crate::update) fn authored(&self) -> Option<&Runtime> {
        self.authored.as_ref()
    }

    /// Write only the existing ordinary Waiting journal. The immutable
    /// author result is consumed under its same borrowed transaction/root;
    /// an unchanged image has no new journal or publication handoff.
    pub(in crate::update) fn author_waiting_pending(
        self,
        layout: &Layout,
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.author_waiting_pending_with(layout, |_| (), || ())
    }

    #[cfg(test)]
    pub(in crate::update) fn author_waiting_pending_with_interruption(
        self,
        layout: &Layout,
        before_rename: impl FnOnce(&Path),
        after_rename: impl FnOnce(),
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.author_waiting_pending_with(layout, before_rename, after_rename)
    }

    fn author_waiting_pending_with(
        self,
        layout: &Layout,
        before_rename: impl FnOnce(&Path),
        after_rename: impl FnOnce(),
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.observation.author_candidate_waiting(
            layout,
            self.authored.as_ref(),
            &self.source,
            before_rename,
            after_rename,
        )
    }
}

/// Exact unselected Standalone generation, or a Desktop/no-standby no-op.
/// Only an active Standalone author may consume this handoff to write an
/// ordinary Pending. Desktop/no-standby or inactive standby has no Pending
/// authority and cannot change a standby selector here.
#[allow(
    dead_code,
    reason = "prepared standalone; ordinary publication remains disabled"
)]
pub(in crate::update) struct PreparedHistoricalStandaloneCandidate<'a> {
    observation: PreparedHistoricalOrdinary<'a>,
    authored: Option<Runtime>,
    source: PreparedImageSource,
}

#[allow(
    dead_code,
    reason = "prepared standalone; ordinary publication remains disabled"
)]
impl<'a> PreparedHistoricalStandaloneCandidate<'a> {
    pub(in crate::update) fn observation(&self) -> &PreparedHistoricalOrdinary<'a> {
        &self.observation
    }

    pub(in crate::update) fn authored(&self) -> Option<&Runtime> {
        self.authored.as_ref()
    }

    pub(in crate::update) fn recheck(&self, layout: &Layout) -> Result<(), InstallError> {
        self.observation.reobserve(layout)?;
        self.source.verify()?;
        self.observation.reobserve(layout)?;
        Ok(())
    }

    pub(in crate::update) fn author_waiting_pending(
        self,
        layout: &Layout,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        self.author_waiting_pending_with(layout, |_| (), || ())
    }

    #[cfg(test)]
    pub(in crate::update) fn author_waiting_pending_with_interruption(
        self,
        layout: &Layout,
        before_rename: impl FnOnce(&Path),
        after_rename: impl FnOnce(),
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        self.author_waiting_pending_with(layout, before_rename, after_rename)
    }

    fn author_waiting_pending_with(
        self,
        layout: &Layout,
        before_rename: impl FnOnce(&Path),
        after_rename: impl FnOnce(),
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        let before = &self.observation;
        let current = before.current();
        // Ordinary Standalone pending publication exists only for the
        // active Standalone installer. An inactive Desktop standby is
        // owned by a separate, standby-only ordinary operation.
        if current.record.kind != RuntimeKind::Standalone
            || before
                .standalone()
                .is_none_or(|standby| standby.dir != current.dir)
        {
            return Err(update_changed());
        }
        let candidate = self.authored.as_ref().ok_or_else(unverified)?;
        before
            .author_candidate_waiting(
                layout,
                Some(candidate),
                &self.source,
                before_rename,
                after_rename,
            )?
            .ok_or_else(unverified)
    }
}

impl<'a> PreparedHistoricalOrdinary<'a> {
    // Both historical archive and Desktop author results go through the
    // same ordinary Waiting journal handoff. The typed authors own route
    // eligibility; this method owns the shared recovered-cut/rename proof.
    fn author_candidate_waiting(
        &self,
        layout: &Layout,
        candidate: Option<&Runtime>,
        source: &PreparedImageSource,
        before_rename: impl FnOnce(&Path),
        after_rename: impl FnOnce(),
    ) -> Result<Option<PreparedHistoricalOrdinary<'a>>, InstallError> {
        self.reobserve(layout)?;
        self.require_settled_failed_standby_adjustment()?;
        source.verify()?;
        let Some(candidate) = candidate else {
            self.reobserve(layout)?;
            return Ok(None);
        };
        if !self.incomplete_stages().is_empty()
            || self.pending().is_some_and(|pending| {
                !matches!(pending.phase, Phase::Waiting | Phase::Failed)
                    || pending.previous.as_deref() != Some(self.verified.current.as_str())
                    || self.effective_pending_standby() != self.verified.standalone.as_deref()
            })
        {
            // Leave an interrupted publication or rollback, including a
            // selected prior candidate, to the existing recovery owner.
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
        let pending = waiting_pending(candidate, Some(self.current()), self.standalone())?;
        // This exact recovered Waiting replacement is the only generic
        // writer allowed to consume a stable adjusted Failed. Its newly
        // generated Pending names the effective, not original, standby.
        self.write_pending_owner_checked(
            layout,
            &pending,
            None,
            |temporary| {
                before_rename(temporary);
                source.verify()
            },
            || {
                after_rename();
                source.verify()
            },
        )
        .map(Some)
    }
}

#[derive(PartialEq, Eq)]
struct Selector {
    id: String,
    identity: ObservedIdentity,
}

#[derive(PartialEq, Eq)]
struct HistoricalCut {
    root: ObservedIdentity,
    parent: ObservedIdentity,
    runtimes: ObservedIdentity,
    receipt: ObservedEntry,
    pending: Option<ObservedEntry>,
    staged: Option<ObservedIdentity>,
    adjustment_stage: Option<Selector>,
    current: Selector,
    standalone: Option<Selector>,
    entries: BTreeMap<String, String>,
    namespace: (String, crate::legacy_retirement::HistoricalLauncherCut),
}

impl HistoricalCut {
    fn only_added_candidate(&self, after: &Self, id: &str, physical: &str) -> bool {
        // Only the contents of runtimes/ may change. Its own timestamps,
        // size and link count may follow the new direct child, but its
        // physical directory, owner and mode must still be the same.
        self.root == after.root
            && self.parent == after.parent
            && same_physical_owner_mode(&self.runtimes, &after.runtimes)
            && self.receipt == after.receipt
            && self.pending == after.pending
            && self.staged == after.staged
            && self.adjustment_stage == after.adjustment_stage
            && self.current == after.current
            && self.standalone == after.standalone
            && self.namespace == after.namespace
            && !self.entries.contains_key(id)
            && after.entries.len() == self.entries.len() + 1
            && after.entries.get(id).is_some_and(|entry| entry == physical)
            && self
                .entries
                .iter()
                .all(|(name, entry)| after.entries.get(name) == Some(entry))
    }

    // One private journal leaf may be created/replaced in the installation
    // root. All other state, including the runtime directory's metadata and
    // every runtime image, must still be the exact post-author observation.
    fn same_except_root_journal(&self, after: &Self) -> bool {
        same_physical_owner_mode(&self.root, &after.root)
            && self.parent == after.parent
            && self.runtimes == after.runtimes
            && self.receipt == after.receipt
            && self.adjustment_stage == after.adjustment_stage
            && self.current == after.current
            && self.standalone == after.standalone
            && self.entries == after.entries
            && self.namespace == after.namespace
    }

    fn only_staged_journal(&self, after: &Self, staged: &ObservedIdentity) -> bool {
        self.staged.is_none()
            && after.staged.as_ref() == Some(staged)
            && self.pending == after.pending
            && self.same_except_root_journal(after)
    }

    fn only_replaced_pending(
        &self,
        after: &Self,
        written: &ObservedIdentity,
        staged: &ObservedIdentity,
    ) -> bool {
        self.staged.is_none()
            && after.staged.is_none()
            && after
                .pending
                .as_ref()
                .is_some_and(|pending| &pending.identity == written)
            && layout::same_renamed_leaf(staged, written)
            && self.same_except_root_journal(after)
    }

    fn same_except_bin_leaf(&self, after: &Self) -> bool {
        self.root == after.root
            && self.parent == after.parent
            && self.runtimes == after.runtimes
            && self.receipt == after.receipt
            && self.pending == after.pending
            && self.adjustment_stage == after.adjustment_stage
            && self.current == after.current
            && self.standalone == after.standalone
            && self.entries == after.entries
            && self.namespace.0 == after.namespace.0
            && same_physical_owner_mode(&self.namespace.1.directory, &after.namespace.1.directory)
    }

    fn only_staged_stable(&self, after: &Self, leaf: &layout::StagedStableLeaf<'_>) -> bool {
        self.staged.is_none()
            && after.staged.as_ref() == Some(leaf.identity())
            && match leaf.contents() {
                layout::StableLeafContents::Launcher(_) => {
                    self.same_except_bin_leaf(after)
                        && self.namespace.1.leaves == after.namespace.1.leaves
                }
                layout::StableLeafContents::Selector(_) => {
                    self.same_except_root_journal(after) && self.pending == after.pending
                }
            }
    }

    fn only_published_stable(
        &self,
        after: &Self,
        leaf: &layout::StagedStableLeaf<'_>,
        installed: &ObservedIdentity,
        target: &str,
    ) -> bool {
        if self.staged.is_some()
            || after.staged.is_some()
            || !layout::same_renamed_leaf(leaf.identity(), installed)
        {
            return false;
        }
        match leaf.contents() {
            layout::StableLeafContents::Launcher(_) => {
                let Ok(name) = leaf.destination().to_str() else {
                    return false;
                };
                self.same_except_bin_leaf(after)
                    && self.namespace.1.leaves.len() == after.namespace.1.leaves.len()
                    && after
                        .namespace
                        .1
                        .leaves
                        .get(name)
                        .is_some_and(|(identity, _)| identity == installed)
                    && self.namespace.1.leaves.iter().all(|(key, entry)| {
                        key == name || after.namespace.1.leaves.get(key) == Some(entry)
                    })
            }
            layout::StableLeafContents::Selector(_) => {
                let exact =
                    |selector: &Selector| selector.id == target && &selector.identity == installed;
                self.same_except_selectors(after)
                    && self.adjustment_stage == after.adjustment_stage
                    && match leaf.destination().to_bytes() {
                        b"current" => self.standalone == after.standalone && exact(&after.current),
                        b"standalone" => {
                            self.current == after.current
                                && after.standalone.as_ref().is_some_and(exact)
                        }
                        _ => false,
                    }
            }
        }
    }

    fn same_except_selectors(&self, after: &Self) -> bool {
        same_physical_owner_mode(&self.root, &after.root)
            && self.parent == after.parent
            && self.runtimes == after.runtimes
            && self.receipt == after.receipt
            && self.pending == after.pending
            && self.entries == after.entries
            && self.namespace == after.namespace
    }

    fn only_added_adjustment_stage(
        &self,
        after: &Self,
        leaf: &layout::StagedStableLeaf<'_>,
        target: &str,
    ) -> bool {
        self.staged.is_none()
            && after.staged.is_none()
            && self.adjustment_stage.is_none()
            && after
                .adjustment_stage
                .as_ref()
                .is_some_and(|stage| stage.id == target && &stage.identity == leaf.identity())
            && self.current == after.current
            && self.standalone == after.standalone
            && self.same_except_selectors(after)
    }

    fn only_renamed_adjustment_stage(
        &self,
        after: &Self,
        leaf: &layout::StagedStableLeaf<'_>,
        installed: &ObservedIdentity,
        target: &str,
    ) -> bool {
        self.staged.is_none()
            && after.staged.is_none()
            && self
                .adjustment_stage
                .as_ref()
                .is_some_and(|stage| stage.id == target && &stage.identity == leaf.identity())
            && after.adjustment_stage.is_none()
            && self.current == after.current
            && after
                .standalone
                .as_ref()
                .is_some_and(|standby| standby.id == target && &standby.identity == installed)
            && layout::same_renamed_leaf(leaf.identity(), installed)
            && self.same_except_selectors(after)
    }

    fn only_cleaned_private_stable(&self, after: &Self, launcher: bool) -> bool {
        self.staged.is_none()
            && after.staged.is_none()
            && if launcher {
                self.same_except_bin_leaf(after)
                    && self.namespace.1.leaves == after.namespace.1.leaves
            } else {
                self.same_except_root_journal(after) && self.pending == after.pending
            }
    }

    fn only_removed_pending(&self, after: &Self) -> bool {
        self.staged.is_none()
            && after.staged.is_none()
            && self.pending.is_some()
            && after.pending.is_none()
            && self.same_except_root_journal(after)
    }
}

impl<'a> PreparedHistoricalOrdinary<'a> {
    // The actual stable-leaf writer supplies its staged descriptor. Both
    // active publication/rollback and inactive standby publication use
    // the same exact cut comparison before making its rename visible.
    fn require_staged_stable(
        &self,
        layout: &Layout,
        leaf: &layout::StagedStableLeaf<'_>,
    ) -> Result<(), InstallError> {
        let JournalClassification::PreparedHistorical(verified) = layout
            .classify_journal_with_parent(
                self.root,
                Some(self.transaction),
                Some(HistoricalStaged::Stable(leaf)),
            )?
        else {
            return Err(unverified());
        };
        if !self.verified.cut.only_staged_stable(&verified.cut, leaf) {
            return Err(unverified());
        }
        Ok(())
    }

    fn observe_published_stable(
        &self,
        layout: &Layout,
        leaf: &layout::StagedStableLeaf<'_>,
        target: &str,
        pending: Option<&Pending>,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        let installed = leaf.observe_installed()?;
        let after = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        if !self
            .verified
            .cut
            .only_published_stable(&after.verified.cut, leaf, &installed, target)
            || after.pending() != pending
        {
            return Err(unverified());
        }
        Ok(after)
    }

    // The exact old cut may include an already persisted owned standby
    // stage or this writer's actual still-borrowed stable descriptor.
    pub(in crate::update) fn require_staged_journal(
        &self,
        layout: &Layout,
        staged: &StagedJournal<'_>,
    ) -> Result<(), InstallError> {
        self.require_staged_journal_with(layout, staged, None)
    }

    fn require_staged_journal_with(
        &self,
        layout: &Layout,
        staged: &StagedJournal<'_>,
        stable: Option<&layout::StagedStableLeaf<'_>>,
    ) -> Result<(), InstallError> {
        let staged_cut = match stable {
            Some(stable) => HistoricalStaged::JournalAndStable {
                journal: staged,
                stable,
            },
            None => HistoricalStaged::Journal(staged),
        };
        let JournalClassification::PreparedHistorical(verified) = layout
            .classify_journal_with_parent(self.root, Some(self.transaction), Some(staged_cut))?
        else {
            return Err(unverified());
        };
        if !self
            .verified
            .cut
            .only_staged_journal(&verified.cut, staged.identity)
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn observe_borrowed_adjustment_stage(
        &self,
        layout: &Layout,
        leaf: &layout::StagedStableLeaf<'_>,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        let JournalClassification::PreparedHistorical(verified) = layout
            .classify_journal_with_parent(
                self.root,
                Some(self.transaction),
                Some(HistoricalStaged::Stable(leaf)),
            )?
        else {
            return Err(unverified());
        };
        Ok(PreparedHistoricalOrdinary {
            transaction: self.transaction,
            root: self.root,
            verified,
        })
    }

    // The same precise descriptor-bound ordinary journal writer is used
    // by candidate handoff and later same-owner phase changes. Callers
    // derive the exact proposed Pending from their verified phase/refs.
    fn write_pending_exact(
        &self,
        layout: &Layout,
        pending: &Pending,
        before_rename: impl FnOnce(&Path) -> Result<(), InstallError>,
        after_rename: impl FnOnce() -> Result<(), InstallError>,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        self.reobserve(layout)?;
        self.require_no_failed_standby_adjustment()?;
        if pending.historical_standby_adjustment.is_some() {
            return Err(update_in_progress());
        }
        self.write_pending_owner_checked(layout, pending, None, before_rename, after_rename)
    }

    /// Native descriptor write/readback shared by ordinary phases and the
    /// dedicated Failed adjustment owner. Its callers derive and authorize
    /// the exact record before entering this single physical writer.
    fn write_pending_owner_checked(
        &self,
        layout: &Layout,
        pending: &Pending,
        stable: Option<&layout::StagedStableLeaf<'_>>,
        before_rename: impl FnOnce(&Path) -> Result<(), InstallError>,
        after_rename: impl FnOnce() -> Result<(), InstallError>,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        if let Some(stable) = stable {
            if self
                .observe_borrowed_adjustment_stage(layout, stable)?
                .verified
                .cut
                != self.verified.cut
            {
                return Err(unverified());
            }
        } else {
            self.reobserve(layout)?;
        }
        let journal = PendingJournal::Ordinary(pending.clone());
        let (written, staged_identity) = layout.write_pending_journal_checked(
            self.root,
            &journal,
            self.pending().is_none(),
            |staged| {
                before_rename(
                    &layout
                        .root()
                        .join(std::ffi::OsStr::from_bytes(staged.name.to_bytes())),
                )?;
                if stable.is_some() {
                    self.require_staged_journal_with(layout, staged, stable)
                } else {
                    self.require_staged_journal(layout, staged)
                }
            },
        )?;
        after_rename()?;
        let observation = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        let cut = &observation.verified.cut;
        if let Some(stable) = stable {
            if cut
                .adjustment_stage
                .as_ref()
                .is_none_or(|stage| &stage.identity != stable.identity())
                || stable.observe_temporary()? != *stable.identity()
            {
                return Err(unverified());
            }
        }
        let identity = ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
            &layout.root().join(PENDING),
            &written,
        )?);
        if !self
            .verified
            .cut
            .only_replaced_pending(cut, &identity, &staged_identity)
            || observation.pending() != Some(pending)
        {
            return Err(unverified());
        }
        // An exact durable record may survive a lost acknowledgement.
        // No successful prepared handoff without this exact readback.
        Ok(observation)
    }
}

fn require_staged_selector(
    leaf: &layout::StagedStableLeaf<'_>,
    expected: &str,
) -> Result<(), InstallError> {
    if !matches!(leaf.contents(), layout::StableLeafContents::Selector(target)
        if target == Path::new(layout::RUNTIMES).join(expected))
    {
        return Err(unverified());
    }
    Ok(())
}

fn same_physical_owner_mode(before: &ObservedIdentity, after: &ObservedIdentity) -> bool {
    (
        before.device,
        before.inode,
        before.uid,
        before.gid,
        before.mode,
    ) == (after.device, after.inode, after.uid, after.gid, after.mode)
}

impl Layout {
    /// The caller already owns the ordinary installation transaction and
    /// holds the actual root descriptor (idle lease for lifecycle mutations).
    /// Do not acquire another lock or return a grant from an unlocked read.
    #[allow(dead_code, reason = "prepared reader for the later ordinary owner")]
    pub(in crate::update) fn prepare_historical_ordinary<'a>(
        &self,
        transaction: &'a File,
        root: &'a File,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        match self.classify_journal_with_parent(root, Some(transaction), None)? {
            JournalClassification::PreparedHistorical(verified) => Ok(PreparedHistoricalOrdinary {
                transaction,
                root,
                verified,
            }),
            _ => Err(unverified()),
        }
    }

    pub(super) fn require_historical_completed_local(
        &self,
        directory: &File,
        transaction: Option<&File>,
        transition: &LegacyTransition,
        pending: Option<Pending>,
        staged: Option<HistoricalStaged<'_, '_>>,
    ) -> Result<VerifiedHistorical, InstallError> {
        let parent_path = self.root().parent().ok_or_else(unverified)?;
        let opened;
        let parent = match transaction {
            Some(transaction) => transaction,
            None => {
                // Ordinary guards are refusal-only and may not own a
                // transaction. Open a read-only descriptor, never lock it.
                opened = open(parent_path)?;
                &opened
            }
        };
        let verified = self.observe_historical_ordinary(
            directory,
            parent,
            transition,
            pending.as_ref(),
            staged,
        )?;
        let after = self.observe_historical_ordinary(
            directory,
            parent,
            transition,
            pending.as_ref(),
            staged,
        )?;
        if verified.cut != after.cut {
            return Err(unverified());
        }
        Ok(verified)
    }

    fn observe_historical_ordinary(
        &self,
        directory: &File,
        parent: &File,
        transition: &LegacyTransition,
        pending: Option<&Pending>,
        staged: Option<HistoricalStaged<'_, '_>>,
    ) -> Result<VerifiedHistorical, InstallError> {
        let root = self.root();
        let parent_path = root.parent().ok_or_else(unverified)?;
        let root_identity = owned_directory(root, directory)?;
        let parent_identity = owned_directory(parent_path, parent)?;
        let require_layout = || -> Result<(), InstallError> {
            if self.legacy_layout_identity(parent, directory)? != transition.layout
                || owned_directory(root, directory)? != root_identity
                || owned_directory(parent_path, parent)? != parent_identity
            {
                return Err(unverified());
            }
            crate::require_plain_unix_descriptor_permissions(parent_path, parent)?;
            crate::require_plain_unix_descriptor_permissions(root, directory)
        };
        require_layout()?;
        let receipt = self.verify_legacy_historical_record(directory, transition)?;
        if let Some(origin) = pending.and_then(|pending| pending.historical_restart_origin.as_ref())
        {
            // The reserved witness is historical Booting-only. Even its
            // read-only recovery classification must belong to this root.
            if origin.root != physical_directory(&directory.metadata().map_err(|_| unverified())?) {
                return Err(unverified());
            }
        }
        let pending_cut = observe_ordinary_pending(root, directory, pending)?;
        let adjustment =
            pending.and_then(|pending| pending.historical_standby_adjustment.as_deref());
        // A combined stage is meaningful only for the existing reserved
        // adjustment. Ordinary publication still has one exact private leaf.
        if adjustment.is_none() && matches!(staged, Some(HistoricalStaged::JournalAndStable { .. }))
        {
            return Err(unverified());
        }
        let borrowed_standby = adjustment.and_then(|_| staged.and_then(HistoricalStaged::stable));
        let transient = if adjustment.is_some() {
            staged
                .and_then(HistoricalStaged::journal)
                .map(HistoricalStaged::Journal)
        } else {
            staged
        };
        let staged_cut = transient
            .map(|staged| observe_historical_stage(root, directory, staged))
            .transpose()?;
        let current = owned_selector(root, directory, c"current")?.ok_or_else(unverified)?;
        let standalone = owned_selector(root, directory, c"standalone")?;
        let adjustment_stage = failed_standby::observe_adjustment_stage(
            root,
            directory,
            adjustment,
            borrowed_standby,
        )?;
        let mut expected = std::collections::HashSet::from([
            b"bin".as_slice(),
            layout::RUNTIMES.as_bytes(),
            layout::CURRENT.as_bytes(),
            COMPLETED_RECEIPT.as_bytes(),
            b".legacy-retired".as_slice(),
        ]);
        if standalone.is_some() {
            expected.insert(layout::STANDALONE.as_bytes());
        }
        if pending.is_some() {
            expected.insert(PENDING.as_bytes());
        }
        if let Some((name, _)) = &adjustment_stage
            && !expected.insert(name.as_bytes())
        {
            return Err(unverified());
        }
        if let Some(name) = transient.and_then(staged_root_name)
            && !expected.insert(name.to_bytes())
        {
            return Err(unverified());
        }
        visit_directory_names(directory, expected.len(), |name| {
            if !expected.remove(name.to_bytes()) {
                return Err(unverified());
            }
            Ok(())
        })
        .map_err(|_| unverified())?;
        if !expected.is_empty() {
            return Err(unverified());
        }

        let lineage = transition
            .migration_lineage_sha256
            .as_ref()
            .ok_or_else(unverified)?;
        let original = transition.candidate.as_ref().ok_or_else(unverified)?;
        let plan = transition
            .stable_retirement
            .as_ref()
            .ok_or_else(unverified)?;
        if crate::legacy_retirement::inventory(plan)? != transition.expected_retired {
            return Err(unverified());
        }
        let runtimes = open_optional_directory(directory, c"runtimes")?.ok_or_else(unverified)?;
        let path = root.join(layout::RUNTIMES);
        let runtimes_identity = owned_directory(&path, &runtimes)?;
        crate::require_plain_unix_descriptor_permissions(&path, &runtimes)?;
        if runtimes_identity.device != receipt.identity.device
            || !observable_mode(&runtimes.metadata().map_err(|_| unverified())?)
            || runtimes_identity.mode & 0o022 != 0
        {
            return Err(unverified());
        }
        let mut complete = BTreeMap::new();
        let mut incomplete = BTreeSet::new();
        let mut entries = BTreeMap::new();
        let mut ids = BTreeSet::new();
        visit_directory_names(&runtimes, MAX_RUNTIME_ENTRIES, |name| {
            let leaf = name.to_str().map_err(|_| unverified())?;
            let stage_id = leaf.strip_prefix(".staging-");
            let id = stage_id.unwrap_or(leaf);
            let (kind, version) = canonical_runtime_name(id)?;
            // A final generation and a staging directory cannot be two
            // observations of the same writer-created generation identity.
            if !ids.insert(id.to_owned()) || stage_id.is_some() && id == original.id {
                return Err(unverified());
            }
            let dir = open_optional_directory(&runtimes, name)?.ok_or_else(unverified)?;
            let dir_path = path.join(leaf);
            let identity = owned_directory(&dir_path, &dir)?;
            if identity.device != runtimes_identity.device
                || !observable_mode(&dir.metadata().map_err(|_| unverified())?)
                || identity.mode & 0o022 != 0
            {
                return Err(unverified());
            }
            let physical = crate::legacy_retirement::historical_tree_fingerprint(&dir_path)?;
            match read_runtime_metadata_at(&path, &runtimes, name)? {
                None if stage_id.is_some() => {
                    // The existing staging writer can be interrupted before
                    // writing runtime.json. Do not mistake a malformed or
                    // unreadable record for absence or select this stage.
                    require_absent_record(&dir_path, &dir)?;
                    crate::image::verify_incomplete_candidate(&dir_path)?;
                    require_absent_record(&dir_path, &dir)?;
                    incomplete.insert(leaf.to_owned());
                }
                None => return Err(unverified()),
                Some(runtime) => {
                    if runtime.record.kind != kind
                        || runtime.record.version != version
                        || runtime.record.legacy_lineage_sha256.as_ref() != Some(lineage)
                        || runtime.record.ssh_bridge != BUNDLE_HAS_SSH_BRIDGE
                        || match kind {
                            RuntimeKind::Desktop => runtime
                                .record
                                .binaries
                                .as_ref()
                                .is_none_or(|path| !path.is_absolute()),
                            RuntimeKind::Standalone => runtime.record.binaries.is_some(),
                        }
                        || id == original.id
                            && (runtime.record.kind != RuntimeKind::Desktop
                                || runtime.record.version != original.version
                                || runtime.record.binaries.as_ref() != Some(&original.binaries)
                                || runtime.image_sha256.as_deref()
                                    != Some(transition.binding.candidate_content_sha256.as_str()))
                    {
                        return Err(unverified());
                    }
                    crate::image::verify_unpublished_candidate(&runtime.dir)?;
                    layout::check_installed(&runtime)?;
                    let again =
                        read_runtime_metadata_at(&path, &runtimes, name)?.ok_or_else(unverified)?;
                    if again.record != runtime.record || again.image_sha256 != runtime.image_sha256
                    {
                        return Err(unverified());
                    }
                    if stage_id.is_none() {
                        complete.insert(id.to_owned(), runtime);
                    }
                }
            }
            if owned_directory(&dir_path, &dir)? != identity
                || crate::legacy_retirement::historical_tree_fingerprint(&dir_path)? != physical
            {
                return Err(unverified());
            }
            entries.insert(leaf.to_owned(), physical);
            Ok(())
        })
        .map_err(|_| unverified())?;

        let active = complete.get(&current.id).ok_or_else(unverified)?;
        let standby = standalone
            .as_ref()
            .map(|selector| require_standalone(&complete, &selector.id))
            .transpose()?;
        let launcher_sources = match pending {
            None => {
                if active.record.kind == RuntimeKind::Standalone
                    && standby.is_none_or(|standby| standby.dir != active.dir)
                {
                    return Err(unverified());
                }
                vec![active]
            }
            Some(pending) if adjustment.is_some() => {
                // Reuse the ordinary Failed topology check against its
                // original retained standby reference. Adjusted state may
                // only select the already recovered previous Desktop and
                // its exact prior launcher pair; no mixed rollback here.
                let original = require_standalone(
                    &complete,
                    pending.standalone.as_deref().ok_or_else(unverified)?,
                )?;
                verify_pending_topology(pending, &complete, active, Some(original))?;
                vec![active]
            }
            Some(pending) => verify_pending_topology(pending, &complete, active, standby)?,
        };
        // Reuse the original retained retirement/launcher proof. During an
        // ordinary publication or rollback the two stable leaves are copied
        // independently, each from a verified candidate or previous image.
        let namespace = crate::legacy_retirement::verify_historical_namespace(
            self,
            plan,
            directory,
            &launcher_sources,
            transient.and_then(staged_launcher),
        )?;
        require_layout()?;
        if owned_selector(root, directory, c"current")?.as_ref() != Some(&current)
            || owned_selector(root, directory, c"standalone")? != standalone
            || failed_standby::observe_adjustment_stage(
                root,
                directory,
                adjustment,
                borrowed_standby,
            )? != adjustment_stage
            || self.verify_legacy_historical_record(directory, transition)? != receipt
            || observe_ordinary_pending(root, directory, pending)? != pending_cut
            || transient
                .map(|staged| observe_historical_stage(root, directory, staged))
                .transpose()?
                != staged_cut
            || owned_directory(&path, &runtimes)? != runtimes_identity
        {
            return Err(unverified());
        }
        let cut = HistoricalCut {
            root: root_identity,
            parent: parent_identity,
            runtimes: runtimes_identity,
            receipt,
            pending: pending_cut,
            staged: staged_cut,
            adjustment_stage: adjustment_stage.map(|(_, selector)| selector),
            current,
            standalone,
            entries,
            namespace,
        };
        let adjustment = adjustment
            .map(|adjustment| {
                failed_standby::verify_adjustment(
                    adjustment,
                    transition,
                    &cut,
                    &complete,
                    borrowed_standby.is_some(),
                )
            })
            .transpose()?;
        Ok(VerifiedHistorical {
            lineage: lineage.clone(),
            pending: pending.cloned(),
            current: cut.current.id.clone(),
            standalone: cut.standalone.as_ref().map(|selector| selector.id.clone()),
            runtimes: complete,
            incomplete,
            adjustment,
            cut,
        })
    }
}

/// The ordinary writer emits one of these kinds, the actual semver, and
/// its unique lowercase hexadecimal suffix. A staging prefix is never
/// part of the identity stored in a selector or pending journal.
fn canonical_runtime_name(id: &str) -> Result<(RuntimeKind, &str), InstallError> {
    if !crate::host_inspection::is_runtime_id(id) {
        return Err(unverified());
    }
    let (kind, rest) = if let Some(rest) = id.strip_prefix("desktop-") {
        (RuntimeKind::Desktop, rest)
    } else {
        (
            RuntimeKind::Standalone,
            id.strip_prefix("standalone-").ok_or_else(unverified)?,
        )
    };
    let (version, suffix) = rest.rsplit_once('-').ok_or_else(unverified)?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || parse_version(version).is_err()
    {
        return Err(unverified());
    }
    Ok((kind, version))
}

fn require_absent_record(path: &Path, directory: &File) -> Result<(), InstallError> {
    if !open_at(
        directory,
        c"runtime.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        || !fs::symlink_metadata(path.join(layout::RECORD))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        return Err(unverified());
    }
    Ok(())
}

fn staged_root_name<'a>(staged: HistoricalStaged<'a, '_>) -> Option<&'a CStr> {
    match staged {
        HistoricalStaged::Journal(staged) => Some(staged.name),
        HistoricalStaged::Stable(staged) => match staged.contents() {
            layout::StableLeafContents::Selector(_) => Some(staged.temporary()),
            layout::StableLeafContents::Launcher(_) => None,
        },
        HistoricalStaged::JournalAndStable { .. } => None,
    }
}

fn staged_launcher<'a, 'b>(
    staged: HistoricalStaged<'a, 'b>,
) -> Option<&'a layout::StagedStableLeaf<'b>> {
    match staged {
        HistoricalStaged::Stable(leaf)
            if matches!(leaf.contents(), layout::StableLeafContents::Launcher(_)) =>
        {
            Some(leaf)
        }
        _ => None,
    }
}

fn observe_historical_stage(
    root: &Path,
    directory: &File,
    staged: HistoricalStaged<'_, '_>,
) -> Result<ObservedIdentity, InstallError> {
    match staged {
        HistoricalStaged::Journal(staged) => observe_staged_journal(root, directory, staged),
        HistoricalStaged::Stable(leaf) => {
            match leaf.contents() {
                layout::StableLeafContents::Launcher(_)
                    if leaf.directory_path() == root.join("bin") => {}
                layout::StableLeafContents::Selector(_)
                    if leaf.directory_path() == root
                        && owned_directory(root, leaf.directory())?
                            == owned_directory(root, directory)? => {}
                _ => return Err(unverified()),
            }
            leaf.observe_temporary()
        }
        HistoricalStaged::JournalAndStable { .. } => Err(unverified()),
    }
}

fn observe_staged_journal(
    root: &Path,
    directory: &File,
    staged: &StagedJournal<'_>,
) -> Result<ObservedIdentity, InstallError> {
    let path = root.join(std::ffi::OsStr::from_bytes(staged.name.to_bytes()));
    let before = crate::legacy_permissions::require_same_open(&path, staged.file)?;
    let identity = ObservedIdentity::from(&before);
    if &identity != staged.identity
        || !before.is_file()
        || !observable_mode(&before)
        || before.mode() & 0o7777 != 0o600
        || identity.device != directory.metadata().map_err(|_| unverified())?.dev()
        || identity.size != staged.bytes.len() as u64
        || staged.bytes.len() > MAX_PENDING_JOURNAL_BYTES
    {
        return Err(unverified());
    }
    let mut file = open_at(
        directory,
        staged.name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(|_| unverified())?;
    crate::require_plain_unix_descriptor_permissions(&path, &file)?;
    if ObservedIdentity::from(&crate::legacy_permissions::require_same_open(&path, &file)?)
        != identity
    {
        return Err(unverified());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(staged.bytes.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unverified())?;
    if bytes != staged.bytes
        || ObservedIdentity::from(&crate::legacy_permissions::require_same_open(&path, &file)?)
            != identity
        || ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
            &path,
            staged.file,
        )?) != identity
    {
        return Err(unverified());
    }
    Ok(identity)
}

fn observe_ordinary_pending(
    root: &Path,
    directory: &File,
    pending: Option<&Pending>,
) -> Result<Option<ObservedEntry>, InstallError> {
    let Some(pending) = pending else {
        if !open_at(
            directory,
            c"pending-install.json",
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            || !fs::symlink_metadata(root.join(PENDING))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            return Err(unverified());
        }
        return Ok(None);
    };
    let observed = observe_journal(root, directory, JournalSlot::Pending, false)?;
    // Exact bytes emitted by the existing ordinary writer. Do not accept
    // unknown fields or a differently encoded journal once lineaged.
    let bytes = serde_json::to_vec(pending).map_err(|_| unverified())?;
    if observed.content
        != (crate::ObservedContent::File {
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        })
        || observed.identity.size != bytes.len() as u64
    {
        return Err(unverified());
    }
    Ok(Some(observed))
}

fn owned_selector(
    root: &Path,
    directory: &File,
    name: &CStr,
) -> Result<Option<Selector>, InstallError> {
    let path = root.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let Some(id) = read_local_runtime_link(directory, name)? else {
        if !fs::symlink_metadata(&path).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            return Err(unverified());
        }
        return Ok(None);
    };
    let before = fs::symlink_metadata(&path).map_err(|_| unverified())?;
    crate::legacy_permissions::no_link_acl(&path)?;
    if !before.is_symlink()
        || !observable_mode(&before)
        || before.dev() != directory.metadata().map_err(|_| unverified())?.dev()
        || read_local_runtime_link(directory, name)?.as_ref() != Some(&id)
        || ObservedIdentity::from(&fs::symlink_metadata(&path).map_err(|_| unverified())?)
            != ObservedIdentity::from(&before)
    {
        return Err(unverified());
    }
    Ok(Some(Selector {
        id,
        identity: ObservedIdentity::from(&before),
    }))
}

fn require_standalone<'a>(
    complete: &'a BTreeMap<String, Runtime>,
    id: &str,
) -> Result<&'a Runtime, InstallError> {
    complete
        .get(id)
        .filter(|runtime| runtime.record.kind == RuntimeKind::Standalone)
        .ok_or_else(unverified)
}

fn verify_pending_topology<'a>(
    pending: &Pending,
    complete: &'a BTreeMap<String, Runtime>,
    active: &Runtime,
    standby: Option<&Runtime>,
) -> Result<Vec<&'a Runtime>, InstallError> {
    let previous_id = pending.previous.as_deref().ok_or_else(unverified)?;
    if previous_id == pending.candidate
        || pending.standalone.as_deref() == Some(pending.candidate.as_str())
        || (pending.phase == Phase::Failed) != pending.error.is_some()
        || pending.phase == Phase::Failed && pending.confirmation.is_some()
    {
        return Err(unverified());
    }
    let previous = complete.get(previous_id).ok_or_else(unverified)?;
    let candidate = complete.get(&pending.candidate).ok_or_else(unverified)?;
    let prior_standby = pending
        .standalone
        .as_deref()
        .map(|id| require_standalone(complete, id))
        .transpose()?;
    if previous.record.kind == RuntimeKind::Standalone
        && prior_standby.is_none_or(|standby| standby.dir != previous.dir)
        || active.dir != previous.dir && active.dir != candidate.dir
    {
        return Err(unverified());
    }
    let prior_selector =
        standby.map(|runtime| &runtime.dir) == prior_standby.map(|runtime| &runtime.dir);
    if candidate.record.kind == RuntimeKind::Desktop {
        if !prior_selector {
            return Err(unverified());
        }
    } else {
        // A Standalone archive is a standby-only change while Desktop owns
        // the installation. Its ordinary pending publication is possible
        // only when the previous standalone owns the active selection.
        if previous.record.kind != RuntimeKind::Standalone
            || !prior_selector && standby.is_none_or(|runtime| runtime.dir != candidate.dir)
        {
            return Err(unverified());
        }
        // Immediate publication (Waiting/Retiring) switches standby before
        // current. Only rollback can restore standby while current is new.
        if active.dir == candidate.dir && prior_selector {
            if pending.phase == Phase::Waiting {
                return Err(unverified());
            }
            // restore_previous copies both prior launcher leaves before
            // restoring standby, then restores current last.
            return Ok(vec![previous]);
        }
        if active.dir == previous.dir
            && !prior_selector
            && matches!(pending.phase, Phase::Waiting | Phase::Retiring)
        {
            // Forward publication copies both candidate leaves before
            // changing standby. A protected Booting/Failed rollback may
            // restore the previous launcher leaves before that standby.
            return Ok(vec![candidate]);
        }
    }
    // Waiting/Retiring may have completed the immediate publication just
    // before pending removal; explicit restart rollback may start from any
    // of Retiring/Booting/Failed. Waiting cannot have started rollback from
    // an already swapped current.
    if pending.phase == Phase::Waiting && active.dir == candidate.dir {
        Ok(vec![candidate])
    } else {
        Ok(vec![previous, candidate])
    }
}
