//! Initial exact completion of the selected receipt. No admission, history
//! authorization or ordinary update. Only the uninterrupted moving owner
//! can seal a completed receipt; recovery never writes in that slot.

use super::*;
use crate::legacy_transition::{LegacyBootGeneration, UNSEALED_CONTINUITY};
use seal::{ReservedField, ReservedRecord, SealFile, canonical_record};
use selection::{
    FreshSelection, intent_value, intent_value_at_generation, proof_digest_at_generation,
    require_final_config, selection_value,
};
use sha2::Digest;

use legacy_completion::unverified as completion_unverified;

impl Layout {
    /// Complete the exact selected legacy receipt under the installation
    /// and idle locks with a trusted, fresh native provider and boot
    /// observation. Success is prepared storage evidence only, not serving
    /// admission. An already sealed completion may only reopen read-only.
    pub fn complete_legacy_receipt(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
    ) -> Result<(), InstallError> {
        self.complete_legacy_receipt_with_pins(
            desktop,
            provider,
            observe_boot,
            LegacyStablePermissionObservation::verify_released_predecessor,
        )
    }

    pub(in crate::update::legacy_permission_receipt) fn complete_legacy_receipt_with_pins(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        mut observe_boot: impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let mut locked = self.lock_receipt_inner(desktop, true)?;
        let mut transition = locked.existing.clone().ok_or_else(completion_unverified)?;
        let completion = transition
            .completion
            .as_ref()
            .ok_or_else(completion_unverified)?;
        if transition.migration_lineage_sha256.is_none()
            || completion.historical_authorization != UNSEALED_CONTINUITY
        {
            return Err(completion_unverified());
        }
        let pending = locked.slot == JournalSlot::Pending;
        // A moved but unsealed receipt is an unknown effect gap. No
        // descriptor writer may be opened on recovery in the completed slot.
        if pending && completion.final_seal != UNSEALED_CONTINUITY
            || !pending
                && (completion.final_seal == UNSEALED_CONTINUITY
                    || completion.decision == UNSEALED_CONTINUITY)
        {
            return Err(completion_unverified());
        }
        let config = BoundConfigTarget::open(&locked, &transition, provider)?;
        let mut fresh = |locked: &LockedReceipt,
                         journal: &LegacyTransition|
         -> Result<FreshSelection, InstallError> {
            let observed = self.observe_stored_boot(
                locked,
                desktop,
                journal,
                &config,
                provider,
                &mut observe_boot,
                &verify_pins,
            )?;
            require_final_config(journal, &observed)?;
            if !observed.0.has_selected_pointer() {
                return Err(completion_unverified());
            }
            Ok(observed)
        };
        let before = fresh(&locked, &transition)?;
        let mut file =
            SealFile::open_at_slot(self, &locked.idle, locked.slot, &before.0.pending, pending)?;
        file.require_observed(&canonical_record(&transition)?, &before.0.pending)?;
        if !pending {
            let proof = ReservedRecord::new(&transition, ReservedField::FinalSeal)?;
            require_final_chain(&transition, &file, &before, &before.1)?;
            if fresh(&locked, &transition)? != before {
                return Err(completion_unverified());
            }
            return file.require_observed(&proof.actual, &before.0.pending);
        }

        require_selection_chain(&transition, &file, &before)?;
        let decision = ReservedRecord::new(&transition, ReservedField::CompletionDecision)?;
        let expected = completion_value(
            b"app.svode.legacy.completion-decision.v1",
            &decision,
            &file,
            &before,
        )?;
        // An exact durable decision while still pending allows only the
        // original no-effect retry, with its valid pre-rename selection.
        if fresh(&locked, &transition)? != before {
            return Err(completion_unverified());
        }
        let pre = if completion.decision == UNSEALED_CONTINUITY {
            let bytes = file.complete(&decision, &expected, &before.0.pending, &locked.idle)?;
            ReservedField::CompletionDecision.set(&mut transition, expected.clone())?;
            if canonical_record(&transition)? != bytes {
                return Err(completion_unverified());
            }
            let after = fresh(&locked, &transition)?;
            before.0.require_only_field_write(&after.0)?;
            if before.1 != after.1 || before.2 != after.2 {
                return Err(completion_unverified());
            }
            file.require_observed(&bytes, &after.0.pending)?;
            after
        } else {
            if completion.decision != expected {
                return Err(completion_unverified());
            }
            before
        };
        // Require a new exact pre-effect observation, not a previously
        // returned status. The original selected proof must still verify.
        if fresh(&locked, &transition)? != pre {
            return Err(completion_unverified());
        }
        require_selection_chain(&transition, &file, &pre)?;
        if completion_value(
            b"app.svode.legacy.completion-decision.v1",
            &decision,
            &file,
            &pre,
        )? != expected
        {
            return Err(completion_unverified());
        }
        let bytes = canonical_record(&transition)?;
        let (root, _) = pre.0.topology.locations.selection_snapshot()?;
        let moved = file.move_to_completed(self, &locked.idle, root, &pre.0.pending, &bytes)?;

        // Only this live transaction can carry the verified pre-effect
        // chain across the exclusive rename and into the final seal.
        locked.slot = JournalSlot::Completed;
        let post = fresh(&locked, &transition)?;
        if post.0.topology.locations.selection_snapshot()?.0 != &moved.0
            || post.0.pending != moved.1
            || pre.0.binding != post.0.binding
            || pre.0.inventory != post.0.inventory
            || pre.0.tree != post.0.tree
            || pre.0.topology.original != post.0.topology.original
            || pre.0.topology.plan != post.0.topology.plan
            || pre.1 != post.1
            || pre.2 != post.2
        {
            return Err(completion_unverified());
        }
        pre.0
            .topology
            .locations
            .require_only_completion_change(&post.0.topology.locations)?;
        file.require_observed(&bytes, &post.0.pending)?;
        let proof = ReservedRecord::new(&transition, ReservedField::FinalSeal)?;
        let expected = completion_value(
            b"app.svode.legacy.final-completion-seal.v1",
            &proof,
            &file,
            &post,
        )?;
        if fresh(&locked, &transition)? != post {
            return Err(completion_unverified());
        }
        let bytes = file.complete(&proof, &expected, &post.0.pending, &locked.idle)?;
        ReservedField::FinalSeal.set(&mut transition, expected.clone())?;
        if canonical_record(&transition)? != bytes {
            return Err(completion_unverified());
        }
        let sealed = fresh(&locked, &transition)?;
        post.0.require_only_field_write(&sealed.0)?;
        if post.1 != sealed.1
            || post.2 != sealed.2
            || completion_value(
                b"app.svode.legacy.final-completion-seal.v1",
                &proof,
                &file,
                &sealed,
            )? != expected
        {
            return Err(completion_unverified());
        }
        file.require_observed(&bytes, &sealed.0.pending)
    }
}

fn require_selection_chain(
    transition: &LegacyTransition,
    file: &SealFile,
    observed: &FreshSelection,
) -> Result<(), InstallError> {
    let selection = transition
        .selection
        .as_ref()
        .ok_or_else(completion_unverified)?;
    let intent = ReservedRecord::new(transition, ReservedField::ActivationIntent)?;
    if selection.selection_seal == UNSEALED_CONTINUITY
        || intent_value(&intent, file, observed)? != selection.activation_intent
    {
        return Err(completion_unverified());
    }
    let proof = ReservedRecord::new(transition, ReservedField::SelectionSeal)?;
    if selection_value(&proof, file, observed)? != selection.selection_seal {
        return Err(completion_unverified());
    }
    Ok(())
}

/// The pre-rename selection seal cannot be recomputed from the intentionally
/// changed root. Its actual value and the decision are bound by the exact
/// initial final seal. Normal completion uses the actual observed B1;
/// historical authorization alone may supply the validated recorded B1.
pub(super) fn require_final_chain(
    transition: &LegacyTransition,
    file: &SealFile,
    observed: &FreshSelection,
    original_b1: &LegacyBootGeneration,
) -> Result<(), InstallError> {
    let selection = transition
        .selection
        .as_ref()
        .ok_or_else(completion_unverified)?;
    let completion = transition
        .completion
        .as_ref()
        .ok_or_else(completion_unverified)?;
    let intent = ReservedRecord::new(transition, ReservedField::ActivationIntent)?;
    let proof = ReservedRecord::new(transition, ReservedField::FinalSeal)?;
    if selection.selection_seal == UNSEALED_CONTINUITY
        || completion.decision == UNSEALED_CONTINUITY
        || completion.final_seal == UNSEALED_CONTINUITY
        || intent_value_at_generation(&intent, file, observed, original_b1)?
            != selection.activation_intent
        || completion_value_at_generation(
            b"app.svode.legacy.final-completion-seal.v1",
            &proof,
            file,
            observed,
            original_b1,
        )? != completion.final_seal
    {
        return Err(completion_unverified());
    }
    Ok(())
}

fn completion_value(
    domain: &[u8],
    record: &ReservedRecord,
    file: &SealFile,
    observed: &FreshSelection,
) -> Result<String, InstallError> {
    completion_value_at_generation(domain, record, file, observed, &observed.1)
}

fn completion_value_at_generation(
    domain: &[u8],
    record: &ReservedRecord,
    file: &SealFile,
    observed: &FreshSelection,
    generation: &LegacyBootGeneration,
) -> Result<String, InstallError> {
    use crate::release_catalog::fingerprint_field as field;
    // The exact original canonical receipt, B0, intent, selection, and
    // actual decision (for final seal) are retained in digest_record.
    let mut digest = proof_digest_at_generation(domain, record, file, observed, generation)?;
    let topology = observed
        .0
        .topology
        .locations
        .continuity_sha256()
        .ok_or_else(completion_unverified)?;
    field(&mut digest, topology.as_bytes());
    let proof = format!("{:x}", digest.finalize());
    if proof == UNSEALED_CONTINUITY {
        return Err(completion_unverified());
    }
    Ok(proof)
}
