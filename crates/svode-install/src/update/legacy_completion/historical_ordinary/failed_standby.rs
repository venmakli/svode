//! Native exact read of the reserved historical Failed standby adjustment.
//! The generic ordinary writers remain fenced until its dedicated owner
//! can persist the adjustment intent and stage/rename readback.

use super::*;
use crate::host_inspection::{
    HistoricalStandbyAdjustment, HistoricalStandbyFile, HistoricalStandbyLaunchers,
    HistoricalStandbyRuntime, HistoricalStandbySelection, HistoricalStandbyState,
};

mod writer;
#[cfg(test)]
pub(in crate::update) use writer::FailedStandbyCheckpoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum FailedStandbyCut {
    Stable,
    Intent,
    /// Only within the actual writer's held native selector descriptor.
    BorrowedStage,
    Staged,
    StagedAbsent,
    Renamed,
}

// A durable named stage is observed through the same descriptor-bound
// selector reader as current/standalone. Mere absence of an unrecorded
// stage never supplies authority to adopt any other selector.
pub(super) fn observe_recorded_stage(
    root: &Path,
    directory: &File,
    adjustment: Option<&HistoricalStandbyAdjustment>,
) -> Result<Option<(String, Selector)>, InstallError> {
    let Some(HistoricalStandbyState::Staged { temporary, .. }) =
        adjustment.map(|value| &value.state)
    else {
        return Ok(None);
    };
    let name = CString::new(temporary.name.as_str()).map_err(|_| unverified())?;
    Ok(owned_selector(root, directory, &name)?.map(|selector| (temporary.name.clone(), selector)))
}

pub(super) fn observe_adjustment_stage(
    root: &Path,
    directory: &File,
    adjustment: Option<&HistoricalStandbyAdjustment>,
    borrowed: Option<&layout::StagedStableLeaf<'_>>,
) -> Result<Option<(String, Selector)>, InstallError> {
    let recorded = observe_recorded_stage(root, directory, adjustment)?;
    let Some(leaf) = borrowed else {
        return Ok(recorded);
    };
    let adjustment = adjustment.ok_or_else(unverified)?;
    let (target, bound) = match &adjustment.state {
        HistoricalStandbyState::Intent { to, .. } => (&to.id, false),
        HistoricalStandbyState::Staged { to, .. } => (&to.id, true),
        HistoricalStandbyState::Stable { .. } => return Err(unverified()),
    };
    if leaf.directory_path() != root
        || leaf.destination().to_bytes() != layout::STANDALONE.as_bytes()
        || owned_directory(root, leaf.directory())? != owned_directory(root, directory)?
    {
        return Err(unverified());
    }
    require_staged_selector(leaf, target)?;
    let actual = (
        leaf.temporary()
            .to_str()
            .map_err(|_| unverified())?
            .to_owned(),
        Selector {
            id: target.clone(),
            identity: leaf.observe_temporary()?,
        },
    );
    if bound && recorded.as_ref() != Some(&actual) {
        return Err(unverified());
    }
    Ok(Some(actual))
}

pub(super) fn verify_adjustment(
    adjustment: &HistoricalStandbyAdjustment,
    transition: &LegacyTransition,
    cut: &HistoricalCut,
    complete: &BTreeMap<String, Runtime>,
    borrowed: bool,
) -> Result<FailedStandbyCut, InstallError> {
    if adjustment.layout != transition.layout
        || adjustment.root_mode != cut.root.mode
        || adjustment.parent_mode != cut.parent.mode
        || adjustment.runtime_parent_mode != cut.runtimes.mode
        || adjustment.runtime_parent != identity_directory(&cut.runtimes)
        || adjustment.lineage
            != *transition
                .migration_lineage_sha256
                .as_ref()
                .ok_or_else(unverified)?
        || adjustment.receipt != file_binding(&cut.receipt)?
        || adjustment.retirement_sha256 != cut.namespace.0
        || adjustment.launchers != launcher_binding(&cut.namespace.1)
        || adjustment.current.selector != cut.current.identity
        || adjustment.current.runtime.id != cut.current.id
    {
        return Err(unverified());
    }
    require_runtime(&adjustment.current.runtime, cut, complete)?;
    require_runtime(&adjustment.failed_candidate, cut, complete)?;
    require_runtime(&adjustment.original_standby, cut, complete)?;
    let selected = cut.standalone.as_ref().ok_or_else(unverified)?;
    let stage = cut.adjustment_stage.as_ref();
    match &adjustment.state {
        HistoricalStandbyState::Stable { selected: expected } => {
            require_runtime(&expected.runtime, cut, complete)?;
            if !matches_selection(expected, selected) || stage.is_some() {
                return Err(unverified());
            }
            Ok(FailedStandbyCut::Stable)
        }
        HistoricalStandbyState::Intent { from, to } => {
            require_runtime(&from.runtime, cut, complete)?;
            require_runtime(to, cut, complete)?;
            if !matches_selection(from, selected) {
                return Err(unverified());
            }
            match stage {
                None if !borrowed => Ok(FailedStandbyCut::Intent),
                Some(stage) if borrowed && stage.id == to.id => Ok(FailedStandbyCut::BorrowedStage),
                _ => Err(unverified()),
            }
        }
        HistoricalStandbyState::Staged {
            from,
            to,
            temporary,
        } => {
            require_runtime(&from.runtime, cut, complete)?;
            require_runtime(to, cut, complete)?;
            if matches_selection(from, selected) {
                match stage {
                    Some(stage) if stage.id == to.id && stage.identity == temporary.selector => {
                        Ok(FailedStandbyCut::Staged)
                    }
                    None => Ok(FailedStandbyCut::StagedAbsent),
                    _ => Err(unverified()),
                }
            } else if selected.id == to.id
                && stage.is_none()
                && layout::same_renamed_leaf(&temporary.selector, &selected.identity)
            {
                Ok(FailedStandbyCut::Renamed)
            } else {
                Err(unverified())
            }
        }
    }
}

fn matches_selection(binding: &HistoricalStandbySelection, actual: &Selector) -> bool {
    binding.runtime.id == actual.id && binding.selector == actual.identity
}

fn require_runtime(
    binding: &HistoricalStandbyRuntime,
    cut: &HistoricalCut,
    complete: &BTreeMap<String, Runtime>,
) -> Result<(), InstallError> {
    if runtime_binding(&binding.id, cut, complete)? != *binding {
        return Err(unverified());
    }
    Ok(())
}

fn runtime_binding(
    id: &str,
    cut: &HistoricalCut,
    complete: &BTreeMap<String, Runtime>,
) -> Result<HistoricalStandbyRuntime, InstallError> {
    let runtime = complete.get(id).ok_or_else(unverified)?;
    Ok(HistoricalStandbyRuntime {
        id: id.to_owned(),
        image_sha256: runtime.image_sha256.clone().ok_or_else(unverified)?,
        physical_sha256: cut.entries.get(id).cloned().ok_or_else(unverified)?,
    })
}

fn identity_directory(identity: &ObservedIdentity) -> crate::legacy_transition::PhysicalDirectory {
    crate::legacy_transition::PhysicalDirectory {
        device: identity.device,
        inode: identity.inode,
        uid: identity.uid,
        gid: identity.gid,
    }
}

fn file_binding(entry: &ObservedEntry) -> Result<HistoricalStandbyFile, InstallError> {
    let crate::ObservedContent::File { sha256 } = &entry.content else {
        return Err(unverified());
    };
    Ok(HistoricalStandbyFile {
        identity: entry.identity.clone(),
        sha256: sha256.clone(),
    })
}

fn launcher_binding(
    cut: &crate::legacy_retirement::HistoricalLauncherCut,
) -> HistoricalStandbyLaunchers {
    HistoricalStandbyLaunchers {
        directory: cut.directory.clone(),
        leaves: cut
            .leaves
            .iter()
            .map(|(name, (identity, sha256))| {
                (
                    name.clone(),
                    HistoricalStandbyFile {
                        identity: identity.clone(),
                        sha256: sha256.clone(),
                    },
                )
            })
            .collect(),
    }
}

// The exact same recovered historical reader owns the initial intent.
impl PreparedHistoricalOrdinary<'_> {
    fn require_recovered_failed_base(&self, layout: &Layout) -> Result<(), InstallError> {
        self.reobserve(layout)?;
        self.require_settled_failed_standby_adjustment()?;
        let pending = self.pending().ok_or_else(update_in_progress)?;
        if pending.phase != Phase::Failed
            || self.current().record.kind != RuntimeKind::Desktop
            || pending.previous.as_deref() != Some(self.verified.current.as_str())
            || self.effective_pending_standby() != self.verified.standalone.as_deref()
        {
            return Err(update_in_progress());
        }
        // A failed active candidate cannot be retried or its incomplete
        // rollback reinterpreted as authorization for standby-only work.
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
        Ok(())
    }

    fn build_failed_standby_intent(
        &self,
        layout: &Layout,
        candidate: &Runtime,
    ) -> Result<HistoricalStandbyAdjustment, InstallError> {
        self.require_recovered_failed_base(layout)?;
        if self.standalone().is_none()
            || candidate.record.kind != RuntimeKind::Standalone
            || self
                .standalone()
                .is_some_and(|old| old.dir == candidate.dir)
        {
            return Err(update_changed());
        }
        let pending = self.pending().ok_or_else(unverified)?;
        let cut = &self.verified.cut;
        let complete = &self.verified.runtimes;
        let selected = cut.standalone.as_ref().ok_or_else(unverified)?;
        let mut adjustment = HistoricalStandbyAdjustment {
            layout: layout.legacy_layout_identity(self.transaction, self.root)?,
            root_mode: cut.root.mode,
            parent_mode: cut.parent.mode,
            runtime_parent: identity_directory(&cut.runtimes),
            runtime_parent_mode: cut.runtimes.mode,
            receipt: file_binding(&cut.receipt)?,
            lineage: self.lineage().to_owned(),
            current: HistoricalStandbySelection {
                runtime: runtime_binding(&cut.current.id, cut, complete)?,
                selector: cut.current.identity.clone(),
            },
            failed_candidate: runtime_binding(&pending.candidate, cut, complete)?,
            original_standby: runtime_binding(
                pending.standalone.as_deref().ok_or_else(unverified)?,
                cut,
                complete,
            )?,
            launchers: launcher_binding(&cut.namespace.1),
            retirement_sha256: cut.namespace.0.clone(),
            state: HistoricalStandbyState::Intent {
                from: HistoricalStandbySelection {
                    runtime: runtime_binding(&selected.id, cut, complete)?,
                    selector: selected.identity.clone(),
                },
                to: runtime_binding(runtime_id(candidate)?, cut, complete)?,
            },
            digest: String::new(),
        };
        adjustment.digest = adjustment.calculate_digest(pending)?;
        adjustment.validate(pending)?;
        Ok(adjustment)
    }

    // Fixture-only author for reader shape tests; the actual writer uses
    // the same exact intent builder, never mocked identities.
    #[cfg(test)]
    pub(in crate::update) fn fixture_failed_standby_intent(
        &self,
        layout: &Layout,
        candidate: &Runtime,
    ) -> Result<HistoricalStandbyAdjustment, InstallError> {
        self.build_failed_standby_intent(layout, candidate)
    }
}
