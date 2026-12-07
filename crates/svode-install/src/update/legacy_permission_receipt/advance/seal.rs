//! The only non-atomic-record write: completion of the exact fixed-width
//! field reserved by the actual B0 owner. No general journal update.

use super::*;
use crate::{
    legacy_permissions::require_same_open,
    legacy_transition::{UNSEALED_CONTINUITY, continuity_seal_changed},
};
use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;

/// The pending file itself necessarily changes mtime/ctime and content when
/// the reserved field is written. All its other native identity fields, and
/// the complete record except that field, remain exact.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SealFileIdentity {
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    links: u64,
    size: u64,
}

impl SealFileIdentity {
    fn from(identity: &crate::ObservedIdentity) -> Self {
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

    fn fingerprint(&self, digest: &mut Sha256) {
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
struct ReservedRecord {
    canonical_unsealed: Vec<u8>,
    actual: Vec<u8>,
    offset: usize,
}

impl ReservedRecord {
    fn new(transition: &LegacyTransition) -> Result<Self, InstallError> {
        let seal = transition
            .continuity_seal
            .as_ref()
            .ok_or_else(continuity_seal_changed)?;
        transition.validate()?;
        let actual = canonical_record(transition)?;
        let mut probe = transition.clone();
        probe.continuity_seal = Some(UNSEALED_CONTINUITY.to_owned());
        let canonical_unsealed = canonical_record(&probe)?;
        let marker = "f".repeat(UNSEALED_CONTINUITY.len());
        probe.continuity_seal = Some(marker.clone());
        let marked = canonical_record(&probe)?;
        let offset = canonical_unsealed
            .iter()
            .zip(&marked)
            .position(|(a, b)| a != b)
            .ok_or_else(continuity_seal_changed)?;
        let end = offset
            .checked_add(UNSEALED_CONTINUITY.len())
            .ok_or_else(continuity_seal_changed)?;
        if canonical_unsealed.len() != marked.len()
            || actual.len() != marked.len()
            || canonical_unsealed.get(offset..end) != Some(UNSEALED_CONTINUITY.as_bytes())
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
            offset,
        })
    }

    fn sealed_bytes(&self, seal: &str) -> Result<Vec<u8>, InstallError> {
        if seal.len() != UNSEALED_CONTINUITY.len() || seal == UNSEALED_CONTINUITY {
            return Err(continuity_seal_changed());
        }
        let mut bytes = self.canonical_unsealed.clone();
        bytes[self.offset..self.offset + UNSEALED_CONTINUITY.len()]
            .copy_from_slice(seal.as_bytes());
        Ok(bytes)
    }
}

fn canonical_record(transition: &LegacyTransition) -> Result<Vec<u8>, InstallError> {
    let pending = PendingJournal::Legacy(Box::new(LegacyPendingRecord {
        legacy_transition: transition.clone(),
    }));
    let bytes = serde_json::to_vec(&pending).map_err(|_| continuity_seal_changed())?;
    if bytes.len() > MAX_PENDING_JOURNAL_BYTES {
        return Err(continuity_seal_changed());
    }
    Ok(bytes)
}

struct SealFile {
    file: File,
    path: PathBuf,
    identity: SealFileIdentity,
}

impl SealFile {
    fn open(
        layout: &Layout,
        idle: &File,
        pending: &ObservedEntry,
        writable: bool,
    ) -> Result<Self, InstallError> {
        let name = CString::new(PENDING).expect("constant");
        let path = layout.root().join(PENDING);
        let flags = if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        } | libc::O_NOFOLLOW
            | libc::O_NONBLOCK;
        let file = open_at(idle, &name, flags, 0).map_err(|_| continuity_seal_changed())?;
        let result = Self {
            file,
            path,
            identity: SealFileIdentity::from(&pending.identity),
        };
        if result.identity.size > MAX_PENDING_JOURNAL_BYTES as u64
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

    fn require_observed(
        &mut self,
        expected: &[u8],
        pending: &ObservedEntry,
    ) -> Result<(), InstallError> {
        if self.read_exact(expected)? != pending.identity {
            return Err(continuity_seal_changed());
        }
        let hash = format!("{:x}", Sha256::digest(expected));
        if pending.content != (crate::ObservedContent::File { sha256: hash }) {
            return Err(continuity_seal_changed());
        }
        Ok(())
    }

    /// No write_all/retry: a short/failed write must never be completed by
    /// guessing a partially changed field. A truly untouched placeholder
    /// can only be retried by the complete same-boot owner.
    fn complete(
        &mut self,
        record: &ReservedRecord,
        seal: &str,
        pending: &ObservedEntry,
        idle: &File,
    ) -> Result<Vec<u8>, InstallError> {
        if record.actual != record.canonical_unsealed {
            return Err(continuity_seal_changed());
        }
        let expected = record.sealed_bytes(seal)?;
        self.require_observed(&record.actual, pending)?;
        let written = self
            .file
            .write_at(seal.as_bytes(), record.offset as u64)
            .map_err(|_| continuity_seal_changed())?;
        if written != UNSEALED_CONTINUITY.len() {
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

fn seal_digest(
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
    field(&mut digest, &record.canonical_unsealed);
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
        let record = ReservedRecord::new(transition)?;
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
