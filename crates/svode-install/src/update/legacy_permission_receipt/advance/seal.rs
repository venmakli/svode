//! The only non-atomic-record write: completion of the exact fixed-width
//! field reserved by the actual B0 owner. No general journal update.

use super::*;
use crate::{
    legacy_permissions::require_same_open,
    legacy_transition::{UNSEALED_CONTINUITY, UNSEALED_INTENT, continuity_seal_changed},
};
use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;

/// The pending file itself necessarily changes mtime/ctime and content when
/// the reserved field is written. All its other native identity fields, and
/// the complete record except that field, remain exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SealFileIdentity {
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    links: u64,
    size: u64,
}

impl SealFileIdentity {
    pub(super) fn from(identity: &crate::ObservedIdentity) -> Self {
        Self {
            device: identity.device,
            inode: identity.inode,
            uid: identity.uid,
            gid: identity.gid,
            mode: identity.mode,
            links: identity.links,
            size: identity.size,
        }
    }

    pub(super) fn fingerprint(&self, digest: &mut Sha256) {
        use crate::release_catalog::fingerprint_field as field;
        for bytes in [
            self.device.to_le_bytes(),
            self.inode.to_le_bytes(),
            self.links.to_le_bytes(),
            self.size.to_le_bytes(),
        ] {
            field(digest, &bytes);
        }
        for bytes in [
            self.uid.to_le_bytes(),
            self.gid.to_le_bytes(),
            self.mode.to_le_bytes(),
        ] {
            field(digest, &bytes);
        }
    }
}

/// Serialize the exact generated journal format, and locate the one reserved
/// field by comparing two canonical serializations. The original catalog may
/// itself contain arbitrary JSON string content; a substring search would
/// be an ambiguous write target. No re-encoding of the receipt is accepted
/// in place of the actual complete raw record.
/// Only the explicitly reserved fixed-width proof fields are writable.
/// This is not a generic journal patch or byte-offset API.
#[derive(Clone, Copy)]
pub(super) enum ReservedField {
    Continuity,
    ActivationIntent,
    SelectionSeal,
    CompletionDecision,
    FinalSeal,
    HistoricalAuthorization,
}

impl ReservedField {
    fn placeholder(self) -> &'static str {
        match self {
            Self::Continuity
            | Self::SelectionSeal
            | Self::CompletionDecision
            | Self::FinalSeal
            | Self::HistoricalAuthorization => UNSEALED_CONTINUITY,
            Self::ActivationIntent => UNSEALED_INTENT,
        }
    }

    fn get(self, transition: &LegacyTransition) -> Result<&str, InstallError> {
        match self {
            Self::Continuity => transition.continuity_seal.as_deref(),
            Self::ActivationIntent => transition
                .selection
                .as_ref()
                .map(|s| s.activation_intent.as_str()),
            Self::SelectionSeal => transition
                .selection
                .as_ref()
                .map(|s| s.selection_seal.as_str()),
            Self::CompletionDecision => transition.completion.as_ref().map(|c| c.decision.as_str()),
            Self::FinalSeal => transition
                .completion
                .as_ref()
                .map(|c| c.final_seal.as_str()),
            Self::HistoricalAuthorization => transition
                .completion
                .as_ref()
                .map(|c| c.historical_authorization.as_str()),
        }
        .ok_or_else(continuity_seal_changed)
    }

    pub(super) fn set(
        self,
        transition: &mut LegacyTransition,
        value: String,
    ) -> Result<(), InstallError> {
        match self {
            Self::Continuity => transition.continuity_seal = Some(value),
            Self::ActivationIntent => {
                transition
                    .selection
                    .as_mut()
                    .ok_or_else(continuity_seal_changed)?
                    .activation_intent = value
            }
            Self::SelectionSeal => {
                transition
                    .selection
                    .as_mut()
                    .ok_or_else(continuity_seal_changed)?
                    .selection_seal = value
            }
            Self::CompletionDecision => {
                transition
                    .completion
                    .as_mut()
                    .ok_or_else(continuity_seal_changed)?
                    .decision = value
            }
            Self::FinalSeal => {
                transition
                    .completion
                    .as_mut()
                    .ok_or_else(continuity_seal_changed)?
                    .final_seal = value
            }
            Self::HistoricalAuthorization => {
                transition
                    .completion
                    .as_mut()
                    .ok_or_else(continuity_seal_changed)?
                    .historical_authorization = value
            }
        }
        Ok(())
    }
}

pub(super) struct ReservedRecord {
    canonical_unsealed: Vec<u8>,
    pub(super) actual: Vec<u8>,
    pub(super) digest_record: Vec<u8>,
    pub(super) offset: usize,
    field: ReservedField,
}

impl ReservedRecord {
    pub(super) fn new(
        transition: &LegacyTransition,
        field: ReservedField,
    ) -> Result<Self, InstallError> {
        let seal = field.get(transition)?;
        let placeholder = field.placeholder();
        transition.validate()?;
        let actual = canonical_record(transition)?;
        let mut probe = transition.clone();
        field.set(&mut probe, placeholder.to_owned())?;
        let canonical_unsealed = canonical_record(&probe)?;
        // B0 canonically excludes the declared future proof values; intent
        // excludes selection's future value. Selection binds the actual
        // B0 seal and intent, and excludes only its own reserved field.
        if let Some(selection) = &mut probe.selection {
            match field {
                ReservedField::Continuity => {
                    selection.activation_intent = UNSEALED_INTENT.to_owned();
                    selection.selection_seal = UNSEALED_CONTINUITY.to_owned();
                }
                ReservedField::ActivationIntent => {
                    selection.selection_seal = UNSEALED_CONTINUITY.to_owned();
                }
                ReservedField::SelectionSeal
                | ReservedField::CompletionDecision
                | ReservedField::FinalSeal
                | ReservedField::HistoricalAuthorization => {}
            }
        }
        // Earlier proofs retain the exact before-B0 reservation bytes.
        // The decision excludes only its own and future field values; the
        // final seal includes the actual decision and canonicalizes its
        // own and the reserved historical authorization. History retains
        // the actual complete prior proof chain.
        if let Some(completion) = &mut probe.completion {
            match field {
                ReservedField::Continuity
                | ReservedField::ActivationIntent
                | ReservedField::SelectionSeal => {
                    *completion = crate::legacy_transition::LegacyCompletion::reserved();
                }
                ReservedField::CompletionDecision => {
                    completion.final_seal = UNSEALED_CONTINUITY.to_owned()
                }
                ReservedField::FinalSeal | ReservedField::HistoricalAuthorization => {}
            }
            completion.historical_authorization = UNSEALED_CONTINUITY.to_owned();
        }
        let digest_record = canonical_record(&probe)?;
        let marker = "f".repeat(placeholder.len());
        let mut marked_probe = transition.clone();
        field.set(&mut marked_probe, marker.clone())?;
        let marked = canonical_record(&marked_probe)?;
        let offset = canonical_unsealed
            .iter()
            .zip(&marked)
            .position(|(a, b)| a != b)
            .ok_or_else(continuity_seal_changed)?;
        let end = offset
            .checked_add(placeholder.len())
            .ok_or_else(continuity_seal_changed)?;
        if canonical_unsealed.len() != marked.len()
            || actual.len() != marked.len()
            || digest_record.len() != marked.len()
            || canonical_unsealed.get(offset..end) != Some(placeholder.as_bytes())
            || marked.get(offset..end) != Some(marker.as_bytes())
            || actual.get(offset..end) != Some(seal.as_bytes())
            || canonical_unsealed.get(..offset) != marked.get(..offset)
            || canonical_unsealed.get(end..) != marked.get(end..)
            || canonical_unsealed.get(..offset) != actual.get(..offset)
            || canonical_unsealed.get(end..) != actual.get(end..)
        {
            return Err(continuity_seal_changed());
        }
        Ok(Self {
            canonical_unsealed,
            actual,
            digest_record,
            offset,
            field,
        })
    }

    fn sealed_bytes(&self, seal: &str) -> Result<Vec<u8>, InstallError> {
        let placeholder = self.field.placeholder();
        if seal.len() != placeholder.len() || seal == placeholder {
            return Err(continuity_seal_changed());
        }
        let mut bytes = self.canonical_unsealed.clone();
        bytes[self.offset..self.offset + placeholder.len()].copy_from_slice(seal.as_bytes());
        Ok(bytes)
    }
}

pub(super) fn canonical_record(transition: &LegacyTransition) -> Result<Vec<u8>, InstallError> {
    let pending = PendingJournal::Legacy(Box::new(LegacyPendingRecord {
        legacy_transition: transition.clone(),
    }));
    let bytes = serde_json::to_vec(&pending).map_err(|_| continuity_seal_changed())?;
    if bytes.len() > MAX_PENDING_JOURNAL_BYTES {
        return Err(continuity_seal_changed());
    }
    Ok(bytes)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteAuthority {
    ReadOnly,
    Pending,
    MovedFinal,
    Historical,
}

pub(super) struct SealFile {
    file: File,
    path: PathBuf,
    slot: JournalSlot,
    authority: WriteAuthority,
    pub(super) identity: SealFileIdentity,
}

impl SealFile {
    pub(super) fn open(
        layout: &Layout,
        idle: &File,
        pending: &ObservedEntry,
        writable: bool,
    ) -> Result<Self, InstallError> {
        Self::open_at_slot(layout, idle, JournalSlot::Pending, pending, writable)
    }

    pub(super) fn open_at_slot(
        layout: &Layout,
        idle: &File,
        slot: JournalSlot,
        pending: &ObservedEntry,
        writable: bool,
    ) -> Result<Self, InstallError> {
        // Completed recovery has no final-seal writer. Only a successful
        // native move of this live pending descriptor can enable that field.
        if slot == JournalSlot::Completed && writable {
            return Err(continuity_seal_changed());
        }
        Self::open_descriptor(
            layout,
            idle,
            slot,
            pending,
            if writable {
                WriteAuthority::Pending
            } else {
                WriteAuthority::ReadOnly
            },
        )
    }

    /// Only the separately verified initial final proof owner can open
    /// this capability. It cannot complete a final seal or any other field.
    pub(super) fn open_historical(
        layout: &Layout,
        idle: &File,
        pending: &ObservedEntry,
    ) -> Result<Self, InstallError> {
        Self::open_descriptor(
            layout,
            idle,
            JournalSlot::Completed,
            pending,
            WriteAuthority::Historical,
        )
    }

    fn open_descriptor(
        layout: &Layout,
        idle: &File,
        slot: JournalSlot,
        pending: &ObservedEntry,
        authority: WriteAuthority,
    ) -> Result<Self, InstallError> {
        let name = CString::new(slot.leaf()).expect("constant");
        let path = layout.root().join(slot.leaf());
        let flags = if authority != WriteAuthority::ReadOnly {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        } | libc::O_NOFOLLOW
            | libc::O_NONBLOCK;
        let file = open_at(idle, &name, flags, 0).map_err(|_| continuity_seal_changed())?;
        let result = Self {
            file,
            path,
            slot,
            authority,
            identity: SealFileIdentity::from(&pending.identity),
        };
        if pending.path != Path::new(slot.leaf())
            || result.identity.size > MAX_PENDING_JOURNAL_BYTES as u64
            || result.identity.device
                != idle
                    .metadata()
                    .map_err(|_| continuity_seal_changed())?
                    .dev()
            || result.metadata()? != pending.identity
        {
            return Err(continuity_seal_changed());
        }
        Ok(result)
    }

    fn metadata(&self) -> Result<crate::ObservedIdentity, InstallError> {
        let before = require_same_open(&self.path, &self.file)?;
        if !before.is_file()
            || !crate::legacy_permissions::observable_mode(&before)
            || before.mode() & 0o7777 != 0o600
            || before.nlink() != 1
        {
            return Err(continuity_seal_changed());
        }
        crate::require_plain_unix_descriptor_permissions(&self.path, &self.file)?;
        let observed = crate::ObservedIdentity::from(&before);
        if SealFileIdentity::from(&observed) != self.identity
            || crate::ObservedIdentity::from(&require_same_open(&self.path, &self.file)?)
                != observed
        {
            return Err(continuity_seal_changed());
        }
        Ok(observed)
    }

    fn read_exact(&mut self, expected: &[u8]) -> Result<crate::ObservedIdentity, InstallError> {
        let before = self.metadata()?;
        if before.size != expected.len() as u64 {
            return Err(continuity_seal_changed());
        }
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|_| continuity_seal_changed())?;
        let mut bytes = Vec::with_capacity(expected.len());
        (&mut self.file)
            .take(MAX_PENDING_JOURNAL_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| continuity_seal_changed())?;
        if bytes != expected || self.metadata()? != before {
            return Err(continuity_seal_changed());
        }
        Ok(before)
    }

    pub(super) fn require_observed(
        &mut self,
        expected: &[u8],
        pending: &ObservedEntry,
    ) -> Result<(), InstallError> {
        if pending.path != Path::new(self.slot.leaf())
            || self.read_exact(expected)? != pending.identity
        {
            return Err(continuity_seal_changed());
        }
        let hash = format!("{:x}", Sha256::digest(expected));
        if pending.content != (crate::ObservedContent::File { sha256: hash }) {
            return Err(continuity_seal_changed());
        }
        Ok(())
    }

    /// Move the same held journal descriptor, never copy/replace/reopen a
    /// different inode. Return the immediate native root and moved receipt
    /// snapshots for comparison with the following full observation.
    pub(super) fn move_to_completed(
        &mut self,
        layout: &Layout,
        idle: &File,
        before_root: &crate::ObservedIdentity,
        before_receipt: &ObservedEntry,
        expected: &[u8],
    ) -> Result<(crate::ObservedIdentity, ObservedEntry), InstallError> {
        use crate::legacy_permissions::observe_journal;
        let root = layout.root();
        let completed = JournalSlot::Completed;
        if self.slot != JournalSlot::Pending
            || self.authority != WriteAuthority::Pending
            || self.path != root.join(PENDING)
            || before_receipt.path != Path::new(PENDING)
        {
            return Err(continuity_seal_changed());
        }
        self.require_observed(expected, before_receipt)?;
        if legacy_retirement::root_observation(root, idle)? != *before_root {
            return Err(continuity_seal_changed());
        }
        legacy_retirement::rename_exclusive(
            idle,
            &CString::new(PENDING).expect("constant"),
            idle,
            &CString::new(completed.leaf()).expect("constant"),
        )
        .map_err(|e| InstallError::io(&root.join(completed.leaf()), e))?;
        // After this effect, any failure leaves the moved receipt untouched.
        // Only this uninterrupted owner may write the final reserved seal.
        self.path = root.join(completed.leaf());
        self.slot = completed;
        self.authority = WriteAuthority::MovedFinal;
        idle.sync_all().map_err(|e| InstallError::io(root, e))?;
        let root_after = legacy_retirement::root_observation(root, idle)?;
        let moved = observe_journal(root, idle, completed, false)?;
        let mut expected_receipt = before_receipt.clone();
        expected_receipt.path = PathBuf::from(completed.leaf());
        expected_receipt.identity.changed = moved.identity.changed;
        if expected_receipt != moved
            || legacy_retirement::root_observation(root, idle)? != root_after
            || layout
                .read_journal_at(idle, JournalSlot::Pending)?
                .is_some()
        {
            return Err(continuity_seal_changed());
        }
        self.require_observed(expected, &moved)?;
        Ok((root_after, moved))
    }

    /// No write_all/retry: a short/failed write must never be completed by
    /// guessing a partially changed field. A truly untouched placeholder
    /// can only be retried by the complete same-boot owner.
    pub(super) fn complete(
        &mut self,
        record: &ReservedRecord,
        seal: &str,
        pending: &ObservedEntry,
        idle: &File,
    ) -> Result<Vec<u8>, InstallError> {
        let (required_slot, authority) = match record.field {
            ReservedField::FinalSeal => (JournalSlot::Completed, WriteAuthority::MovedFinal),
            ReservedField::HistoricalAuthorization => {
                (JournalSlot::Completed, WriteAuthority::Historical)
            }
            _ => (JournalSlot::Pending, WriteAuthority::Pending),
        };
        if self.slot != required_slot
            || self.authority != authority
            || record.actual != record.canonical_unsealed
        {
            return Err(continuity_seal_changed());
        }
        let expected = record.sealed_bytes(seal)?;
        self.require_observed(&record.actual, pending)?;
        let written = self
            .file
            .write_at(seal.as_bytes(), record.offset as u64)
            .map_err(|_| continuity_seal_changed())?;
        if written != record.field.placeholder().len() {
            return Err(continuity_seal_changed());
        }
        self.file
            .sync_all()
            .and_then(|()| idle.sync_all())
            .map_err(|_| continuity_seal_changed())?;
        self.read_exact(&expected)?;
        Ok(expected)
    }
}

pub(super) fn seal_digest(
    record: &ReservedRecord,
    file: &SealFile,
    observed: &StoredSourceObservation,
) -> Result<String, InstallError> {
    use crate::release_catalog::fingerprint_field as field;
    let continuity = observed
        .topology
        .locations
        .continuity_sha256()
        .ok_or_else(continuity_seal_changed)?;
    let mut digest = Sha256::new();
    field(&mut digest, b"app.svode.legacy.post-retirement-seal.v1");
    // The complete canonical record includes original catalog bytes and
    // metadata, B0, host/account, candidate and physical layout bindings.
    field(&mut digest, &record.digest_record);
    field(&mut digest, &(record.offset as u64).to_le_bytes());
    file.identity.fingerprint(&mut digest);
    field(&mut digest, continuity.as_bytes());
    // Independently freshly compared native current supported package.
    field(
        &mut digest,
        observed.tree.root().as_os_str().as_encoded_bytes(),
    );
    field(&mut digest, observed.tree.catalog_sha256().as_bytes());
    field(&mut digest, observed.tree.content_sha256().as_bytes());
    field(&mut digest, observed.tree.source_sha256().as_bytes());
    let seal = format!("{:x}", digest.finalize());
    if seal == UNSEALED_CONTINUITY {
        return Err(continuity_seal_changed());
    }
    Ok(seal)
}

impl Layout {
    pub(super) fn complete_or_verify_continuity(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        transition: &LegacyTransition,
        boundary: LegacyBootBoundary,
        config: &BoundConfigTarget,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: &mut impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(LegacyBootBoundary, crate::LegacyBootGeneration), InstallError> {
        let recorded = transition
            .continuity_seal
            .as_ref()
            .ok_or_else(continuity_seal_changed)?;
        let baseline = transition
            .boot_baseline
            .as_ref()
            .ok_or_else(continuity_seal_changed)?;
        let incomplete = recorded == UNSEALED_CONTINUITY;
        let mut fresh = |journal: &LegacyTransition| {
            self.observe_stored_boot(
                locked,
                desktop,
                journal,
                config,
                provider,
                observe_boot,
                verify_pins,
            )
        };
        // Root metadata is sampled after the final atomic B0 journal write
        // and directory sync. No previous returned observation is reused.
        let (before, generation, before_config) = fresh(transition)?;
        let observed_boundary = if &generation == baseline {
            LegacyBootBoundary::AwaitingRestart
        } else {
            LegacyBootBoundary::ChangedGeneration
        };
        if observed_boundary != boundary
            || (incomplete && observed_boundary != LegacyBootBoundary::AwaitingRestart)
        {
            return Err(continuity_seal_changed());
        }
        let record = ReservedRecord::new(transition, ReservedField::Continuity)?;
        let mut file = SealFile::open(self, &locked.idle, &before.pending, incomplete)?;
        file.require_observed(&record.actual, &before.pending)?;
        let expected = seal_digest(&record, &file, &before)?;
        // Keep the exact native source/known-live/topology and boot stable
        // while opening and comparing the actual final pending descriptor.
        let (current, current_generation, current_config) = fresh(transition)?;
        if current != before || current_generation != generation || current_config != before_config
        {
            return Err(continuity_seal_changed());
        }
        if !incomplete {
            if *recorded != expected {
                return Err(continuity_seal_changed());
            }
            file.require_observed(&record.actual, &before.pending)?;
            return Ok((observed_boundary, generation));
        }
        let bytes = file.complete(&record, &expected, &before.pending, &locked.idle)?;
        let mut sealed = transition.clone();
        sealed.continuity_seal = Some(expected.clone());
        if canonical_record(&sealed)? != bytes {
            return Err(continuity_seal_changed());
        }
        let (after, after_generation, after_config) = fresh(&sealed)?;
        // The file's own timestamps/content necessarily changed, but all
        // exact native topology/source/boot fields and physical file
        // identity must be identical. Re-read the complete post-write bytes.
        if generation != after_generation
            || before_config != after_config
            || before.binding != after.binding
            || before.inventory != after.inventory
            || before.topology != after.topology
            || before.tree != after.tree
            || SealFileIdentity::from(&after.pending.identity) != file.identity
            || seal_digest(&record, &file, &after)? != expected
        {
            return Err(continuity_seal_changed());
        }
        file.require_observed(&bytes, &after.pending)?;
        Ok((LegacyBootBoundary::AwaitingRestart, generation))
    }
}
