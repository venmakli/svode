//! Native exact read of the reserved historical Failed standby adjustment.
//! The generic ordinary writers remain fenced until its dedicated owner
//! can persist the adjustment intent and stage/rename readback.

use super::*;
use crate::host_inspection::{
    HistoricalStandbyAdjustment, HistoricalStandbyFile, HistoricalStandbyLaunchers,
    HistoricalStandbyRuntime, HistoricalStandbySelection, HistoricalStandbyState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::update) enum FailedStandbyCut {
    Stable,
    Intent,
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

pub(super) fn verify_adjustment(
    adjustment: &HistoricalStandbyAdjustment,
    transition: &LegacyTransition,
    cut: &HistoricalCut,
    complete: &BTreeMap<String, Runtime>,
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
            if !matches_selection(from, selected) || stage.is_some() {
                return Err(unverified());
            }
            Ok(FailedStandbyCut::Intent)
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

// Fixture author only. Use the very same actual native observation that the
// later production adjustment writer must consume, never mocked identities.
#[cfg(test)]
impl PreparedHistoricalOrdinary<'_> {
    pub(in crate::update) fn fixture_failed_standby_intent(
        &self,
        layout: &Layout,
        candidate: &Runtime,
    ) -> Result<HistoricalStandbyAdjustment, InstallError> {
        self.reobserve(layout)?;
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
        Ok(adjustment)
    }
}
