//! Offline candidate preparation, stable retirement, sealed B0, guarded B1
//! selection and exact prepared completion in the same Layout owner.
//! No progress grants serving admission.

use super::*;
use crate::legacy_transition::{LegacyReceiptAdvance, StableRetirement, selection_unverified};
use legacy_retirement::SelectionLocation;

mod completion;
mod config;
mod history;
mod seal;
mod selection;
use config::BoundConfigTarget;

#[derive(PartialEq, Eq)]
struct StoredTopology {
    original: Option<LegacyStablePermissionObservation>,
    plan: StableRetirement,
    locations: legacy_retirement::ReceiptTopologyObservation,
}

#[derive(PartialEq, Eq)]
pub(super) struct StoredSourceObservation {
    binding: LegacyTransitionBinding,
    inventory: LegacyRetiredInventory,
    topology: StoredTopology,
    tree: CandidateTreeObservation,
    pending: ObservedEntry,
}

impl StoredSourceObservation {
    pub(super) fn has_selected_pointer(&self) -> bool {
        self.topology.locations.selection_location() == Some(SelectionLocation::Current)
    }
}

#[derive(Clone, Copy)]
enum Advancement {
    ProtectedSelection,
    #[cfg(test)]
    BootAndConfigOnly,
}

impl Advancement {
    fn includes_selection(self) -> bool {
        match self {
            Self::ProtectedSelection => true,
            #[cfg(test)]
            Self::BootAndConfigOnly => false,
        }
    }
}

impl Layout {
    /// Advance only a durable exact stored receipt. A selected candidate
    /// remains under the pending denial and grants no serving authority.
    /// Every retry reopens the exact intent and fresh native observation.
    pub fn advance_legacy_receipt(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
    ) -> Result<LegacyReceiptAdvance, InstallError> {
        self.advance_selected_receipt_with_pins(
            desktop,
            provider,
            observe_boot,
            LegacyStablePermissionObservation::verify_released_predecessor,
        )
    }

    pub(super) fn advance_selected_receipt_with_pins(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyReceiptAdvance, InstallError> {
        self.advance_receipt_inner(
            desktop,
            provider,
            observe_boot,
            verify_pins,
            Advancement::ProtectedSelection,
        )
        .map(|boundary| match boundary {
            LegacyBootBoundary::AwaitingRestart => LegacyReceiptAdvance::AwaitingRestart,
            LegacyBootBoundary::ChangedGeneration => LegacyReceiptAdvance::PreparedSelected,
        })
    }

    // The older isolated B0/config fixtures exercise exactly those
    // mechanisms without selecting a candidate. There is no production
    // fallback to their pre-selection schema.
    #[cfg(test)]
    pub(super) fn advance_legacy_receipt_with_pins(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyBootBoundary, InstallError> {
        self.advance_receipt_inner(
            desktop,
            provider,
            observe_boot,
            verify_pins,
            Advancement::BootAndConfigOnly,
        )
    }

    fn advance_receipt_inner(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        mut observe_boot: impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
        advancement: Advancement,
    ) -> Result<LegacyBootBoundary, InstallError> {
        let locked = self.lock_receipt(desktop)?;
        let mut transition = locked.existing.clone().ok_or_else(receipt_changed)?;
        // Resolve and observe before any new stage/retirement, then hold
        // the exact target/ancestor descriptor through B0 and the seal.
        let config = BoundConfigTarget::open(&locked, &transition, provider)?;
        if advancement.includes_selection() {
            // The new actual candidate is immutable from its first
            // staging write. Never retrofit lineage or completion fields
            // into an earlier prepared candidate/B0.
            if transition.migration_lineage_sha256.is_none()
                || transition.boot_baseline.is_some() && transition.selection.is_none()
                || transition.selection.is_some()
                    && transition
                        .completion
                        .as_ref()
                        .is_none_or(|completion| !completion.is_reserved())
            {
                return Err(selection_unverified());
            }
            if let Some(selection) = &transition.selection {
                let candidate = transition
                    .candidate
                    .as_ref()
                    .ok_or_else(selection_unverified)?;
                if legacy_retirement::observe_selection(self, &selection.stage, &candidate.id)?
                    .location
                    == SelectionLocation::Current
                {
                    // The exact effect alone is not continuity. A crash
                    // after this move cannot open a new seal-writing path.
                    self.verify_prepared_selection(
                        &locked,
                        desktop,
                        &transition,
                        &config,
                        provider,
                        &mut observe_boot,
                        &verify_pins,
                    )?;
                    return Ok(LegacyBootBoundary::ChangedGeneration);
                }
            }
        } else if transition.selection.is_some() || transition.completion.is_some() {
            return Err(selection_unverified());
        }
        let mut verify = |journal: &LegacyTransition, topology: &LegacyTransition| {
            self.require_stored_source(&locked, desktop, journal, topology, provider, &verify_pins)
                .map(|_| ())
        };
        if transition.progress == LegacyTransitionProgress::Retiring {
            if transition.candidate.is_none() {
                let (_, staged) = self.prepare_legacy_candidate_locked(
                    &locked.transaction,
                    &locked.idle,
                    transition,
                    desktop,
                    &mut verify,
                )?;
                transition = staged;
            }
            transition = self.retire_legacy_stable_namespace_locked(
                &locked.transaction,
                &locked.idle,
                transition,
                &mut || Ok(()),
                &mut verify,
            )?;
        }
        if advancement.includes_selection() && transition.selection.is_none() {
            transition =
                self.bind_selection_stage(&locked, desktop, transition, provider, &verify_pins)?;
        }
        let (boundary, transition) = self.observe_legacy_boot_boundary_locked(
            &locked.transaction,
            &locked.idle,
            transition,
            Some(config.binding()),
            |journal| {
                let (observed, generation, _) = self.observe_stored_boot(
                    &locked,
                    desktop,
                    journal,
                    &config,
                    provider,
                    &mut observe_boot,
                    &verify_pins,
                )?;
                Ok(LegacyBootObservation {
                    binding: observed.binding,
                    retired_inventory: observed.inventory,
                    generation,
                })
            },
        )?;
        // No previously returned boot or source proof authorizes the seal
        // or mode closure. Changed boot must verify the exact sealed B0
        // before/after the narrow descriptor-only configuration operation.
        if boundary == LegacyBootBoundary::ChangedGeneration {
            if advancement.includes_selection() {
                self.prepare_candidate_selection(
                    &locked,
                    desktop,
                    transition,
                    &config,
                    provider,
                    &mut observe_boot,
                    &verify_pins,
                )?;
                return Ok(boundary);
            }
            self.close_bound_config(
                &locked,
                desktop,
                &transition,
                &config,
                provider,
                &mut observe_boot,
                &verify_pins,
            )?;
            Ok(boundary)
        } else {
            if transition
                .selection
                .as_ref()
                .is_some_and(|s| s.activation_intent != crate::legacy_transition::UNSEALED_INTENT)
            {
                return Err(selection_unverified());
            }
            self.complete_or_verify_continuity(
                &locked,
                desktop,
                &transition,
                boundary,
                &config,
                provider,
                &mut observe_boot,
                &verify_pins,
            )
            .map(|(boundary, _)| boundary)
        }
    }

    fn observe_stored_boot(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        journal: &LegacyTransition,
        config: &BoundConfigTarget,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: &mut impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<
        (
            StoredSourceObservation,
            crate::LegacyBootGeneration,
            crate::legacy_permissions::LegacyAppConfigTargetObservation,
        ),
        InstallError,
    > {
        if journal.boot_baseline.is_some()
            && journal.config_target.as_ref() != Some(config.binding())
        {
            return Err(crate::legacy_permissions::config_changed());
        }
        let config_before = config.observe(provider, journal.boot_baseline.is_some())?;
        let observed =
            self.require_stored_source(locked, desktop, journal, journal, provider, verify_pins)?;
        let generation = observe_boot()?;
        generation.validate_local()?;
        // Kernel sample is surrounded by fresh complete native observations.
        if self.require_stored_source(locked, desktop, journal, journal, provider, verify_pins)?
            != observed
        {
            return Err(boot_observation_changed());
        }
        let changed_boot = journal
            .boot_baseline
            .as_ref()
            .is_some_and(|baseline| baseline != &generation);
        let config_after = config.observe(provider, changed_boot)?;
        if config_after != config_before {
            return Err(crate::legacy_permissions::config_changed());
        }
        Ok((observed, generation, config_after))
    }

    /// The journal must remain exactly the expected durable record, including
    /// its original receipt. A proposed topology is supplied only by the
    /// existing locked staging helpers before their own journal write.
    pub(super) fn require_stored_source(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        journal: &LegacyTransition,
        topology: &LegacyTransition,
        provider: &mut impl LegacyReceiptProvider,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<StoredSourceObservation, InstallError> {
        let receipt = journal
            .catalog_receipt
            .as_ref()
            .ok_or_else(receipt_changed)?;
        receipt.require_image_location(desktop.version, desktop.binaries, desktop.payload)?;
        let stored = receipt.reopen(
            &journal.binding,
            &locked.identity,
            &journal.expected_retired,
            journal.progress,
        )?;
        // The exact journal inode/content must remain stable across the
        // full native observation. Complete interrupted pending syncs;
        // completed recovery never opens a writer or syncs the receipt.
        let pending = self.exact_receipt_journal(
            &locked.idle,
            locked.slot,
            journal,
            locked.slot == JournalSlot::Pending,
        )?;
        let snapshot = || {
            if self.legacy_layout_identity(&locked.transaction, &locked.idle)? != locked.identity
                || self.exact_receipt_journal(&locked.idle, locked.slot, journal, false)? != pending
            {
                return Err(receipt_changed());
            }
            crate::require_plain_unix_descriptor_permissions(
                self.root().parent().ok_or_else(changed)?,
                &locked.transaction,
            )?;
            let observed =
                self.stored_topology(locked, desktop, journal, topology, &pending, verify_pins)?;
            if self.legacy_layout_identity(&locked.transaction, &locked.idle)? != locked.identity
                || self.exact_receipt_journal(&locked.idle, locked.slot, journal, false)? != pending
            {
                return Err(receipt_changed());
            }
            Ok(observed)
        };
        let before = snapshot()?;
        let inventory = legacy_retirement::inventory(&before.plan)?;
        let paths = before
            .plan
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>();
        let mut old_executables = legacy_retirement::known_source_paths(
            &locked.identity.path,
            &paths,
            topology
                .candidate
                .as_ref()
                .map(|candidate| candidate.id.as_str()),
            topology.launcher_replacement.as_ref(),
        )?;
        if let Some(selection) = &topology.selection {
            for alias in [selection.stage.leaf.as_str(), crate::layout::CURRENT] {
                old_executables.extend(
                    crate::RUNTIME_BINARIES
                        .into_iter()
                        .chain([crate::LEGACY_SERVER_BINARY])
                        .map(|name| locked.identity.path.join(alias).join("bin").join(name)),
                );
            }
            old_executables.sort();
            old_executables.dedup();
        }
        let scope = LegacyReceiptScope {
            legacy_source_sha256: crate::legacy_catalog::source_fingerprint(&inventory)?,
            inventory: inventory.clone(),
            old_executables,
        };
        // There is no first-acquisition branch in this operation. Each call
        // opens the exact currently recorded original catalog independently.
        let (binding, tree) = provider.observe(LegacyCatalogOrigin::Stored(&stored), &scope)?;
        stored.require_same_tree(&tree)?;
        if binding != journal.binding
            || binding.legacy_source_sha256 != scope.legacy_source_sha256
            || inventory != journal.expected_retired
            || snapshot()? != before
        {
            return Err(receipt_changed());
        }
        Ok(StoredSourceObservation {
            binding,
            inventory,
            topology: before,
            tree,
            pending,
        })
    }

    fn stored_topology(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        journal: &LegacyTransition,
        topology: &LegacyTransition,
        pending: &ObservedEntry,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<StoredTopology, InstallError> {
        topology.validate()?;
        if topology.layout != locked.identity
            || topology.binding != journal.binding
            || topology.expected_retired != journal.expected_retired
            || topology.catalog_receipt != journal.catalog_receipt
            || topology.migration_lineage_sha256 != journal.migration_lineage_sha256
            || topology.progress != journal.progress
            || topology.boot_baseline != journal.boot_baseline
            || topology.continuity_seal != journal.continuity_seal
            || topology.config_target != journal.config_target
            || (topology.selection != journal.selection
                || topology.completion != journal.completion)
                && !(journal.selection.is_none()
                    && journal.completion.is_none()
                    && journal.boot_baseline.is_none()
                    && topology
                        .completion
                        .as_ref()
                        .is_some_and(|completion| completion.is_reserved())
                    && topology.selection.as_ref().is_some_and(|selection| {
                        selection.activation_intent == crate::legacy_transition::UNSEALED_INTENT
                            && selection.selection_seal
                                == crate::legacy_transition::UNSEALED_CONTINUITY
                    }))
        {
            return Err(receipt_changed());
        }
        let candidate = topology.candidate.as_ref();
        // Before staging, observe the complete old pinned topology, with
        // the exact pending as its only extra entry. Partial permission
        // normalization must not become candidate-stage authority.
        let original = if candidate.is_none() {
            if !normalizable(topology) {
                return Err(receipt_changed());
            }
            let before = observe(
                self,
                desktop,
                &locked.transaction,
                &locked.idle,
                Some(pending),
            )?;
            verify_pins(&before)?;
            if before.entries.iter().any(ObservedEntry::needs_tightening) {
                return Err(changed());
            }
            Some(before)
        } else {
            None
        };
        let plan = match (&topology.stable_retirement, &topology.launcher_replacement) {
            (Some(plan), Some(_)) if candidate.is_some() => plan.clone(),
            (None, None) if topology.progress == LegacyTransitionProgress::Retiring => {
                legacy_retirement::inspect_receipted(
                    self,
                    desktop.binaries,
                    candidate.map(|c| c.id.as_str()),
                )?
            }
            _ => return Err(receipt_changed()),
        };
        if legacy_retirement::inventory(&plan)? != journal.expected_retired {
            return Err(receipt_changed());
        }
        if let Some(candidate) = candidate {
            if candidate.version != desktop.version
                || candidate.binaries != desktop.binaries
                || candidate.payload != desktop.payload
            {
                return Err(receipt_changed());
            }
            self.verify_retirement_candidate(topology, false)?;
            if let Some(replacement) = &topology.launcher_replacement {
                legacy_retirement::verify_candidate_launcher(self, &candidate.id, replacement)?;
                // Recorded original alias identities can be dangling during
                // retirement; exact placement, not canonical alias lookup,
                // proves they are not selecting the candidate.
            } else {
                self.require_unselected_candidate(&self.runtime_dir(&candidate.id))?;
            }
        }
        let locations = legacy_retirement::observe_receipted_topology(
            self,
            &plan,
            topology.launcher_replacement.as_ref(),
            candidate.map(|c| c.id.as_str()),
            topology.progress == LegacyTransitionProgress::RetiredTopology,
            topology
                .selection
                .as_ref()
                .map(|selection| &selection.stage),
            locked.slot,
        )?;
        if let Some(selection) = &topology.selection {
            if locations.selection_location() == Some(SelectionLocation::Current)
                && selection.activation_intent == crate::legacy_transition::UNSEALED_INTENT
                || locations.selection_location() == Some(SelectionLocation::Staged)
                    && selection.selection_seal != crate::legacy_transition::UNSEALED_CONTINUITY
            {
                return Err(selection_unverified());
            }
        }
        Ok(StoredTopology {
            original,
            plan,
            locations,
        })
    }
}
