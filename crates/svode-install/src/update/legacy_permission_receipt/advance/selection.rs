//! Prepared candidate selection. Only a live uninterrupted owner can
//! complete the post-move proof. Seeing an exact moved symlink on a retry
//! does not establish continuous retirement across the interruption.

use super::*;
use crate::legacy_permissions::LegacyAppConfigTargetObservation;
use crate::legacy_transition::{
    LegacyBootGeneration, LegacyCompletion, LegacyConfigPresence, LegacySelection,
    UNSEALED_CONTINUITY, UNSEALED_INTENT,
};
use seal::{
    ReservedField, ReservedRecord, SealFile, SealFileIdentity, canonical_record, seal_digest,
};
use sha2::{Digest, Sha256};

impl StoredSourceObservation {
    fn require_only_selection_change(
        &self,
        after: &Self,
        before_location: Option<SelectionLocation>,
        after_location: SelectionLocation,
    ) -> Result<(), InstallError> {
        if self.binding != after.binding
            || self.inventory != after.inventory
            || self.tree != after.tree
            || self.pending != after.pending
            || self.topology.original != after.topology.original
            || self.topology.plan != after.topology.plan
        {
            return Err(selection_unverified());
        }
        self.topology.locations.require_only_selection_change(
            &after.topology.locations,
            before_location,
            after_location,
        )
    }

    pub(super) fn require_only_field_write(&self, after: &Self) -> Result<(), InstallError> {
        if self.binding != after.binding
            || self.inventory != after.inventory
            || self.tree != after.tree
            || self.topology != after.topology
            || self.pending.path != after.pending.path
            || SealFileIdentity::from(&self.pending.identity)
                != SealFileIdentity::from(&after.pending.identity)
        {
            return Err(selection_unverified());
        }
        Ok(())
    }
}

pub(super) type FreshSelection = (
    StoredSourceObservation,
    LegacyBootGeneration,
    LegacyAppConfigTargetObservation,
);

impl Layout {
    pub(super) fn bind_selection_stage(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        mut transition: LegacyTransition,
        provider: &mut impl LegacyConfigTargetProvider,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyTransition, InstallError> {
        if transition.selection.is_some()
            || transition.boot_baseline.is_some()
            || transition.progress != LegacyTransitionProgress::RetiredTopology
        {
            return Err(selection_unverified());
        }
        let before = self.require_stored_source(
            locked,
            desktop,
            &transition,
            &transition,
            provider,
            verify_pins,
        )?;
        let candidate = transition
            .candidate
            .as_ref()
            .ok_or_else(selection_unverified)?;
        let stage = legacy_retirement::stage_selection(self, &locked.idle, &candidate.id)?;
        let mut proposed = transition.clone();
        proposed.selection = Some(LegacySelection {
            stage,
            activation_intent: UNSEALED_INTENT.to_owned(),
            selection_seal: UNSEALED_CONTINUITY.to_owned(),
        });
        proposed.completion = Some(LegacyCompletion::reserved());
        let after = self.require_stored_source(
            locked,
            desktop,
            &transition,
            &proposed,
            provider,
            verify_pins,
        )?;
        before.require_only_selection_change(&after, None, SelectionLocation::Staged)?;
        // An interruption before this atomic binding leaves unbound residue,
        // which the exact preselection topology refuses, never adopts.
        self.write_legacy_transition(&locked.transaction, &locked.idle, proposed.clone())?;
        transition = proposed;
        self.require_stored_source(
            locked,
            desktop,
            &transition,
            &transition,
            provider,
            verify_pins,
        )?;
        Ok(transition)
    }

    pub(super) fn prepare_candidate_selection(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        mut transition: LegacyTransition,
        config: &BoundConfigTarget,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: &mut impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let selection = transition
            .selection
            .as_ref()
            .ok_or_else(selection_unverified)?;
        if selection.selection_seal != UNSEALED_CONTINUITY {
            return Err(selection_unverified());
        }
        let (_, generation) = self.complete_or_verify_continuity(
            locked,
            desktop,
            &transition,
            LegacyBootBoundary::ChangedGeneration,
            config,
            provider,
            observe_boot,
            verify_pins,
        )?;
        let incomplete_intent = selection.activation_intent == UNSEALED_INTENT;
        if incomplete_intent {
            self.close_bound_config(
                locked,
                desktop,
                &transition,
                config,
                provider,
                observe_boot,
                verify_pins,
            )?;
        }
        // A durable intent already requires the exact final config result.
        // Never repair a changed target or repeat mode closure on its retry.
        let mut fresh = |journal: &LegacyTransition| -> Result<FreshSelection, InstallError> {
            let now = self.observe_stored_boot(
                locked,
                desktop,
                journal,
                config,
                provider,
                observe_boot,
                verify_pins,
            )?;
            require_final_config(journal, &now)?;
            if now.1 != generation {
                return Err(selection_unverified());
            }
            Ok(now)
        };
        let before = fresh(&transition)?;
        let intent = ReservedRecord::new(&transition, ReservedField::ActivationIntent)?;
        let mut file = SealFile::open(self, &locked.idle, &before.0.pending, incomplete_intent)?;
        file.require_observed(&intent.actual, &before.0.pending)?;
        require_b0(&transition, &file, &before.0)?;
        let expected = intent_value(&intent, &file, &before)?;
        if fresh(&transition)? != before {
            return Err(selection_unverified());
        }
        if incomplete_intent {
            let bytes = file.complete(&intent, &expected, &before.0.pending, &locked.idle)?;
            ReservedField::ActivationIntent.set(&mut transition, expected.clone())?;
            if canonical_record(&transition)? != bytes {
                return Err(selection_unverified());
            }
            let after = fresh(&transition)?;
            before.0.require_only_field_write(&after.0)?;
            if before.1 != after.1 || before.2 != after.2 {
                return Err(selection_unverified());
            }
            require_b0(&transition, &file, &after.0)?;
            if intent_value(&intent, &file, &after)? != expected {
                return Err(selection_unverified());
            }
            file.require_observed(&bytes, &after.0.pending)?;
        } else if selection.activation_intent != expected {
            return Err(selection_unverified());
        }

        // Final fresh exact sealed pre-effect state; the B0 digest
        // canonicalizes only its explicitly reserved later fields.
        let pre = fresh(&transition)?;
        require_b0(&transition, &file, &pre.0)?;
        if intent_value(&intent, &file, &pre)? != expected
            || pre.2 != before.2
            || pre.0.topology.locations.selection_location() != Some(SelectionLocation::Staged)
        {
            return Err(selection_unverified());
        }
        file.require_observed(&canonical_record(&transition)?, &pre.0.pending)?;
        let selection = transition
            .selection
            .as_ref()
            .ok_or_else(selection_unverified)?;
        let candidate = transition
            .candidate
            .as_ref()
            .ok_or_else(selection_unverified)?;
        let (root, symlink) = pre.0.topology.locations.selection_snapshot()?;
        let moved = legacy_retirement::select_stage(
            self,
            &locked.idle,
            &selection.stage,
            &candidate.id,
            root,
            symlink,
        )?;

        // The authorized native move changes root and symlink ctime. All
        // unchanged subtrees are compared independently, with ctime; no
        // snapshot can be invented from the newly occupied pointer alone.
        let post = fresh(&transition)?;
        if post.0.topology.locations.selection_snapshot()? != (&moved.0, &moved.1) {
            return Err(selection_unverified());
        }
        pre.0.require_only_selection_change(
            &post.0,
            Some(SelectionLocation::Staged),
            SelectionLocation::Current,
        )?;
        if pre.1 != post.1 || pre.2 != post.2 {
            return Err(selection_unverified());
        }
        let proof = ReservedRecord::new(&transition, ReservedField::SelectionSeal)?;
        let mut file = SealFile::open(self, &locked.idle, &post.0.pending, true)?;
        file.require_observed(&proof.actual, &post.0.pending)?;
        let expected = selection_value(&proof, &file, &post)?;
        if fresh(&transition)? != post {
            return Err(selection_unverified());
        }
        let bytes = file.complete(&proof, &expected, &post.0.pending, &locked.idle)?;
        ReservedField::SelectionSeal.set(&mut transition, expected.clone())?;
        if canonical_record(&transition)? != bytes {
            return Err(selection_unverified());
        }
        let sealed = fresh(&transition)?;
        post.0.require_only_field_write(&sealed.0)?;
        if post.1 != sealed.1
            || post.2 != sealed.2
            || selection_value(&proof, &file, &sealed)? != expected
        {
            return Err(selection_unverified());
        }
        file.require_observed(&bytes, &sealed.0.pending)
    }

    pub(super) fn verify_prepared_selection(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        transition: &LegacyTransition,
        config: &BoundConfigTarget,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: &mut impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let selection = transition
            .selection
            .as_ref()
            .ok_or_else(selection_unverified)?;
        if selection.selection_seal == UNSEALED_CONTINUITY
            || selection.activation_intent == UNSEALED_INTENT
        {
            // Known effect, unknown continuity: never adopt or seal after
            // a restart, even if the current symlink is physically exact.
            return Err(selection_unverified());
        }
        let mut fresh = || {
            let now = self.observe_stored_boot(
                locked,
                desktop,
                transition,
                config,
                provider,
                observe_boot,
                verify_pins,
            )?;
            require_final_config(transition, &now)?;
            if now.0.topology.locations.selection_location() != Some(SelectionLocation::Current) {
                return Err(selection_unverified());
            }
            Ok(now)
        };
        let before = fresh()?;
        let intent = ReservedRecord::new(transition, ReservedField::ActivationIntent)?;
        let proof = ReservedRecord::new(transition, ReservedField::SelectionSeal)?;
        let mut file = SealFile::open(self, &locked.idle, &before.0.pending, false)?;
        file.require_observed(&proof.actual, &before.0.pending)?;
        if intent_value(&intent, &file, &before)? != selection.activation_intent
            || selection_value(&proof, &file, &before)? != selection.selection_seal
            || fresh()? != before
        {
            return Err(selection_unverified());
        }
        file.require_observed(&proof.actual, &before.0.pending)
    }
}

pub(super) fn require_final_config(
    transition: &LegacyTransition,
    fresh: &FreshSelection,
) -> Result<(), InstallError> {
    if transition
        .boot_baseline
        .as_ref()
        .is_none_or(|baseline| baseline == &fresh.1)
        || transition
            .continuity_seal
            .as_deref()
            .is_none_or(|seal| seal == UNSEALED_CONTINUITY)
    {
        return Err(selection_unverified());
    }
    let mut expected = transition
        .config_target
        .clone()
        .ok_or_else(selection_unverified)?;
    if let LegacyConfigPresence::Present { directory, .. } = &mut expected.target {
        if directory.mode == 0o775 {
            directory.mode = 0o755;
        }
    }
    if fresh.2.binding() != expected {
        return Err(selection_unverified());
    }
    Ok(())
}

fn require_b0(
    transition: &LegacyTransition,
    file: &SealFile,
    observed: &StoredSourceObservation,
) -> Result<(), InstallError> {
    let record = ReservedRecord::new(transition, ReservedField::Continuity)?;
    if observed.topology.locations.selection_location() != Some(SelectionLocation::Staged)
        || Some(seal_digest(&record, file, observed)?.as_str())
            != transition.continuity_seal.as_deref()
    {
        return Err(selection_unverified());
    }
    Ok(())
}

/// The intent binds the exact B0 (including its original receipt and
/// preselection topology), actual B1 and final config binding. This digest
/// remains checkable after the authorized topology change.
pub(super) fn intent_value(
    record: &ReservedRecord,
    file: &SealFile,
    fresh: &FreshSelection,
) -> Result<String, InstallError> {
    intent_value_at_generation(record, file, fresh, &fresh.1)
}

// Only the historical authorization owner may recompute an already
// finalized proof using its recorded B1; it still observes native boot
// independently. The normal selection path always uses the actual sample.
pub(super) fn intent_value_at_generation(
    record: &ReservedRecord,
    file: &SealFile,
    fresh: &FreshSelection,
    generation: &LegacyBootGeneration,
) -> Result<String, InstallError> {
    let digest = proof_digest_at_generation(
        b"app.svode.legacy.activation-intent.v1",
        record,
        file,
        fresh,
        generation,
    )?;
    let proof = format!("{:x}", digest.finalize());
    if proof == UNSEALED_CONTINUITY {
        return Err(selection_unverified());
    }
    Ok(format!("{}{}", generation.generation_sha256, proof))
}

pub(super) fn selection_value(
    record: &ReservedRecord,
    file: &SealFile,
    fresh: &FreshSelection,
) -> Result<String, InstallError> {
    use crate::release_catalog::fingerprint_field as field;
    if fresh.0.topology.locations.selection_location() != Some(SelectionLocation::Current) {
        return Err(selection_unverified());
    }
    let mut digest = proof_digest(
        b"app.svode.legacy.selected-topology-seal.v1",
        record,
        file,
        fresh,
    )?;
    let continuity = fresh
        .0
        .topology
        .locations
        .continuity_sha256()
        .ok_or_else(selection_unverified)?;
    field(&mut digest, continuity.as_bytes());
    let proof = format!("{:x}", digest.finalize());
    if proof == UNSEALED_CONTINUITY {
        return Err(selection_unverified());
    }
    Ok(proof)
}

pub(super) fn proof_digest(
    domain: &[u8],
    record: &ReservedRecord,
    file: &SealFile,
    fresh: &FreshSelection,
) -> Result<Sha256, InstallError> {
    proof_digest_at_generation(domain, record, file, fresh, &fresh.1)
}

pub(super) fn proof_digest_at_generation(
    domain: &[u8],
    record: &ReservedRecord,
    file: &SealFile,
    fresh: &FreshSelection,
    generation: &LegacyBootGeneration,
) -> Result<Sha256, InstallError> {
    use crate::release_catalog::fingerprint_field as field;
    let mut digest = Sha256::new();
    field(&mut digest, domain);
    field(&mut digest, &record.digest_record);
    field(&mut digest, &(record.offset as u64).to_le_bytes());
    file.identity.fingerprint(&mut digest);
    field(
        &mut digest,
        &serde_json::to_vec(generation).map_err(|_| selection_unverified())?,
    );
    field(
        &mut digest,
        &serde_json::to_vec(&fresh.2.binding()).map_err(|_| selection_unverified())?,
    );
    field(
        &mut digest,
        fresh.0.tree.root().as_os_str().as_encoded_bytes(),
    );
    field(&mut digest, fresh.0.tree.catalog_sha256().as_bytes());
    field(&mut digest, fresh.0.tree.content_sha256().as_bytes());
    field(&mut digest, fresh.0.tree.source_sha256().as_bytes());
    Ok(digest)
}
