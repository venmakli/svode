//! Prepared explicit historical authorization. Only a verified final
//! receipt can cross this boundary, before any ordinary root effect.

use super::*;
use crate::legacy_transition::{LegacyBootGeneration, UNSEALED_CONTINUITY};
use seal::{ReservedField, ReservedRecord, SealFile, canonical_record};
use selection::{FreshSelection, require_final_config};
use sha2::{Digest, Sha256};

use legacy_completion::unverified as completion_unverified;

impl Layout {
    /// Bind the original completed proof to its permanent historical
    /// receipt. This is prepared evidence only; no ordinary admission.
    pub fn authorize_legacy_history(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
    ) -> Result<(), InstallError> {
        self.authorize_legacy_history_with_pins(
            desktop,
            provider,
            observe_boot,
            LegacyStablePermissionObservation::verify_released_predecessor,
        )
    }

    pub(in crate::update::legacy_permission_receipt) fn authorize_legacy_history_with_pins(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyConfigTargetProvider,
        mut observe_boot: impl FnMut() -> Result<LegacyBootGeneration, InstallError>,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let locked = self.lock_receipt_inner(desktop, true)?;
        if locked.slot != JournalSlot::Completed {
            return Err(completion_unverified());
        }
        let mut transition = locked.existing.clone().ok_or_else(completion_unverified)?;
        let completion = transition
            .completion
            .as_ref()
            .ok_or_else(completion_unverified)?;
        let recorded = &completion.historical_authorization;
        let incomplete = recorded == UNSEALED_CONTINUITY;
        let original_b1 = recorded_b1(&transition)?;
        let config = BoundConfigTarget::open(&locked, &transition, provider)?;
        let mut fresh = |journal: &LegacyTransition| -> Result<FreshSelection, InstallError> {
            let observed = self.observe_stored_boot(
                &locked,
                desktop,
                journal,
                &config,
                provider,
                &mut observe_boot,
                &verify_pins,
            )?;
            require_final_config(journal, &observed)?;
            if !observed.0.has_selected_pointer() || observed.1.platform != original_b1.platform {
                return Err(completion_unverified());
            }
            Ok(observed)
        };

        // Fresh native boot may have advanced beyond B1; the immutable
        // prefix is used ONLY to recompute the already populated proofs.
        let before = fresh(&transition)?;
        let record = ReservedRecord::new(&transition, ReservedField::HistoricalAuthorization)?;
        let mut file =
            SealFile::open_at_slot(self, &locked.idle, locked.slot, &before.0.pending, false)?;
        file.require_observed(&record.actual, &before.0.pending)?;
        completion::require_final_chain(&transition, &file, &before, &original_b1)?;
        let expected = history_value(&record, &file)?;
        if fresh(&transition)? != before {
            return Err(completion_unverified());
        }
        if !incomplete {
            if *recorded != expected {
                return Err(completion_unverified());
            }
            // Exact lost acknowledgement, not a repeated write or sync.
            return file.require_observed(&record.actual, &before.0.pending);
        }

        // The sole completed-slot historical writer has no final-seal
        // capability. The exact observed inode/contents must still match.
        let mut writer = SealFile::open_historical(self, &locked.idle, &before.0.pending)?;
        if writer.identity != file.identity || fresh(&transition)? != before {
            return Err(completion_unverified());
        }
        let bytes = writer.complete(&record, &expected, &before.0.pending, &locked.idle)?;
        ReservedField::HistoricalAuthorization.set(&mut transition, expected.clone())?;
        if canonical_record(&transition)? != bytes {
            return Err(completion_unverified());
        }
        let after = fresh(&transition)?;
        before.0.require_only_field_write(&after.0)?;
        if before.1 != after.1
            || before.2 != after.2
            || history_value(&record, &writer)? != expected
        {
            return Err(completion_unverified());
        }
        completion::require_final_chain(&transition, &writer, &after, &original_b1)?;
        writer.require_observed(&bytes, &after.0.pending)
    }

    /// Read-only verification of explicitly authorized history for the
    /// journal classifier. Neither original package files nor the old
    /// boot or root timestamps are required after authorization.
    pub(in crate::update) fn verify_legacy_historical_record(
        &self,
        idle: &File,
        transition: &LegacyTransition,
    ) -> Result<ObservedEntry, InstallError> {
        recorded_b1(transition)?;
        let completion = transition
            .completion
            .as_ref()
            .ok_or_else(completion_unverified)?;
        let observed = crate::legacy_permissions::observe_journal(
            self.root(),
            idle,
            JournalSlot::Completed,
            false,
        )?;
        let record = ReservedRecord::new(transition, ReservedField::HistoricalAuthorization)?;
        let mut file =
            SealFile::open_at_slot(self, idle, JournalSlot::Completed, &observed, false)?;
        file.require_observed(&record.actual, &observed)?;
        if history_value(&record, &file)? != completion.historical_authorization {
            return Err(completion_unverified());
        }
        file.require_observed(&record.actual, &observed)?;
        Ok(observed)
    }
}

fn recorded_b1(transition: &LegacyTransition) -> Result<LegacyBootGeneration, InstallError> {
    transition.validate()?;
    let baseline = transition
        .boot_baseline
        .as_ref()
        .ok_or_else(completion_unverified)?;
    baseline.validate_local()?;
    let completion = transition
        .completion
        .as_ref()
        .ok_or_else(completion_unverified)?;
    if completion.decision == UNSEALED_CONTINUITY || completion.final_seal == UNSEALED_CONTINUITY {
        return Err(completion_unverified());
    }
    let intent = &transition
        .selection
        .as_ref()
        .ok_or_else(completion_unverified)?
        .activation_intent;
    let generation = LegacyBootGeneration {
        platform: baseline.platform,
        generation_sha256: intent
            .get(..64)
            .ok_or_else(completion_unverified)?
            .to_owned(),
    };
    generation.validate_local()?;
    if &generation == baseline {
        return Err(completion_unverified());
    }
    Ok(generation)
}

fn history_value(record: &ReservedRecord, file: &SealFile) -> Result<String, InstallError> {
    use crate::release_catalog::fingerprint_field as field;
    let mut digest = Sha256::new();
    field(&mut digest, b"app.svode.legacy.historical-authorization.v1");
    // Includes exact original receipt/lineage/layout/candidate and all
    // populated prior proofs. Only this reserved field is canonicalized.
    field(&mut digest, &record.digest_record);
    field(&mut digest, &(record.offset as u64).to_le_bytes());
    file.identity.fingerprint(&mut digest);
    let value = format!("{:x}", digest.finalize());
    if value == UNSEALED_CONTINUITY {
        return Err(completion_unverified());
    }
    Ok(value)
}
