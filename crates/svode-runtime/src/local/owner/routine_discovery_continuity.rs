//! Installation-local integrity of the one existing discovery namespace.
//! This is not a second marker catalogue, recovery receipt or dispatch proof.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use svode_core::runtime::identity::CallerIdentity;

const ANCHOR_NAME: &CStr = c"routine-discovery-integrity-v1";
pub(super) const MAX_MARKERS: usize = 4096;
const MAX_ANCHOR_BYTES: usize = 2 * 1024 * 1024;

/// Stable physical directory incarnation, not mutable timestamps or a
/// logical path. Unsupported creation evidence is an explicit refusal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DirectoryIdentity {
    folder: String,
    created: SystemTime,
}

impl DirectoryIdentity {
    fn observe(
        file: &File,
        expected: Folder,
        uid: u32,
        private: bool,
        path: &Path,
    ) -> Result<Self, RoutineDiscoveryError> {
        let metadata = file.metadata()?;
        if Folder::from_metadata(&metadata) != Some(expected)
            || metadata.uid() != uid
            || metadata.ino() == 0
            || metadata.mode() & (if private { 0o7077 } else { 0o7022 }) != 0
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        svode_install::require_plain_unix_descriptor_permissions(path, file)
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        let created = metadata.created()?;
        if created.duration_since(SystemTime::UNIX_EPOCH).is_err() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(Self {
            folder: expected.lock_name(),
            created,
        })
    }
}

/// The anchor is reached through the independently held installation
/// directory, outside the replaceable ownership directory itself.
pub(super) struct InstallationDirectory {
    path: PathBuf,
    held: File,
    folder: Folder,
    identity: DirectoryIdentity,
    uid: u32,
}

impl InstallationDirectory {
    fn open_directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }

    pub(super) fn open(
        path: &Path,
        folder: Folder,
        uid: u32,
    ) -> Result<Self, RoutineDiscoveryError> {
        let held = Self::open_directory(path)?;
        let identity = DirectoryIdentity::observe(&held, folder, uid, false, path)?;
        let result = Self {
            path: path.to_path_buf(),
            held,
            folder,
            identity,
            uid,
        };
        result.verify()?;
        Ok(result)
    }

    pub(super) fn verify(&self) -> Result<(), RoutineDiscoveryError> {
        let current = Self::open_directory(&self.path)?;
        if DirectoryIdentity::observe(&self.held, self.folder, self.uid, false, &self.path)?
            != self.identity
            || DirectoryIdentity::observe(&current, self.folder, self.uid, false, &self.path)?
                != self.identity
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    fn open_anchor(&self, flags: libc::c_int) -> io::Result<File> {
        open_at(
            &self.held,
            ANCHOR_NAME,
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600,
        )
    }

    fn require_private_file(&self, file: &File) -> Result<(), RoutineDiscoveryError> {
        svode_install::require_plain_unix_descriptor_permissions(&self.path, file)
            .map_err(|_| RoutineDiscoveryError::Unverified)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnchorBinding {
    installation: DirectoryIdentity,
    ownership: DirectoryIdentity,
    uid: u32,
    machine: Uuid,
    account: CallerIdentity,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkerEvidence {
    file: MarkerFile,
    sha256: [u8; 32],
}

impl MarkerEvidence {
    fn from_record(record: &MarkerRecord) -> Result<Self, RoutineDiscoveryError> {
        // Namespace::read has already required byte-for-byte equality to
        // this canonical encoding and stable native file metadata.
        Ok(Self {
            file: record.file.clone(),
            sha256: Sha256::digest(encode(record)?).into(),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnchorRecord {
    version: u8,
    file: MarkerFile,
    binding: AnchorBinding,
    entries: BTreeMap<Uuid, MarkerEvidence>,
}

impl AnchorRecord {
    fn encode(&self) -> Result<Vec<u8>, RoutineDiscoveryError> {
        if self.entries.len() > MAX_MARKERS || self.entries.keys().any(Uuid::is_nil) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let bytes = serde_json::to_vec(self).map_err(|_| RoutineDiscoveryError::Unverified)?;
        if bytes.len() > MAX_ANCHOR_BYTES {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(bytes)
    }
}

pub(super) struct AnchorObservation {
    record: AnchorRecord,
    file: File,
    snapshot: Metadata,
}

impl AnchorObservation {
    pub(super) fn same_incarnation(&self, other: &Self) -> Result<(), RoutineDiscoveryError> {
        // The anchor content is allowed to advance through exact current
        // marker writes, but replacement or loss is not a continuation.
        if self.record.file != other.record.file
            || self.record.binding != other.record.binding
            || MarkerFile::inspect(&self.file.metadata()?, self.record.binding.uid)?
                != self.record.file
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    pub(super) fn same_as(&self, other: &Self) -> Result<(), RoutineDiscoveryError> {
        if self.record != other.record
            || !same_snapshot(&self.snapshot, &self.file.metadata()?)
            || !same_snapshot(&self.snapshot, &other.snapshot)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }
}

pub(super) struct VerifiedInventory {
    pub(super) anchor: AnchorObservation,
    pub(super) markers: Vec<RoutineDiscoveryMarker>,
}

impl Namespace {
    fn anchor_binding(&self) -> Result<AnchorBinding, RoutineDiscoveryError> {
        self.installation_root.verify()?;
        Ok(AnchorBinding {
            installation: self.installation_root.identity.clone(),
            ownership: DirectoryIdentity::observe(
                &self.held,
                self.identity,
                self.dir.uid,
                true,
                self.dir.directory(),
            )?,
            uid: self.dir.uid,
            machine: self.machine,
            account: self.account,
        })
    }

    fn read_anchor(&self, writable: bool) -> Result<AnchorObservation, RoutineDiscoveryError> {
        let binding = self.anchor_binding()?;
        let mut file = self.installation_root.open_anchor(if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        })?;
        let snapshot = file.metadata()?;
        self.installation_root.require_private_file(&file)?;
        let identity = MarkerFile::inspect(&snapshot, self.dir.uid)?;
        if snapshot.len() == 0 || snapshot.len() > MAX_ANCHOR_BYTES as u64 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take((MAX_ANCHOR_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        let record: AnchorRecord =
            serde_json::from_slice(&bytes).map_err(|_| RoutineDiscoveryError::Unverified)?;
        if record.version != 1
            || record.file != identity
            || record.binding != binding
            || record.encode()? != bytes
            || !same_snapshot(&snapshot, &file.metadata()?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let current = self.installation_root.open_anchor(libc::O_RDONLY)?;
        self.installation_root.require_private_file(&current)?;
        if !same_snapshot(&snapshot, &current.metadata()?) || self.anchor_binding()? != binding {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(AnchorObservation {
            record,
            file,
            snapshot,
        })
    }

    fn evidence(
        markers: &[RoutineDiscoveryMarker],
    ) -> Result<BTreeMap<Uuid, MarkerEvidence>, RoutineDiscoveryError> {
        let entries = markers
            .iter()
            .map(|marker| Ok((marker.intent_id(), MarkerEvidence::from_record(&marker.0)?)))
            .collect::<Result<BTreeMap<_, _>, RoutineDiscoveryError>>()?;
        if entries.len() != markers.len() || entries.len() > MAX_MARKERS {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(entries)
    }

    pub(super) fn verify_continuity(&self) -> Result<VerifiedInventory, RoutineDiscoveryError> {
        let anchor = self.read_anchor(false)?;
        let markers = self.collect_markers()?;
        if Self::evidence(&markers)? != anchor.record.entries {
            return Err(RoutineDiscoveryError::Unverified);
        }
        // The exact complete matching observation can establish its own
        // current durability, including a prior matching publication
        // whose fsync response was lost. No content is changed, and we
        // never sync/adopt a mismatched or incomplete set into the anchor.
        anchor.file.sync_all()?;
        self.installation_root.held.sync_all()?;
        let markers = self.collect_markers()?;
        if Self::evidence(&markers)? != anchor.record.entries {
            return Err(RoutineDiscoveryError::Unverified);
        }
        anchor.same_as(&self.read_anchor(false)?)?;
        Ok(VerifiedInventory { anchor, markers })
    }

    pub(super) fn recheck_continuity(
        &self,
        expected: &AnchorObservation,
    ) -> Result<(), RoutineDiscoveryError> {
        expected.same_as(&self.verify_continuity()?.anchor)
    }

    /// After the exact ordinary marker change, derive the next set from
    /// the previously verified set, not from whichever files happen to
    /// be present. Publish through the same original anchor incarnation.
    fn publish_anchor(
        &self,
        expected: &AnchorObservation,
        entries: BTreeMap<Uuid, MarkerEvidence>,
    ) -> Result<AnchorObservation, RoutineDiscoveryError> {
        let mut current = self.read_anchor(true)?;
        expected.same_as(&current)?;
        if Self::evidence(&self.collect_markers()?)? != entries {
            return Err(RoutineDiscoveryError::Unverified);
        }
        expected.same_as(&self.read_anchor(false)?)?;
        let mut next = current.record.clone();
        next.entries = entries;
        let bytes = next.encode()?;
        self.installation_root.require_private_file(&current.file)?;
        if !same_snapshot(&current.snapshot, &current.file.metadata()?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        // Preserve the original file incarnation. An interruption leaves
        // either unknown/torn contents or a mismatch with the already
        // durably changed marker set; neither can bootstrap/auto-adopt.
        use std::io::{Seek, SeekFrom};
        current.file.seek(SeekFrom::Start(0))?;
        current.file.set_len(0)?;
        current.file.write_all(&bytes)?;
        current.file.sync_all()?;
        self.installation_root.held.sync_all()?;
        let after = self.verify_continuity()?.anchor;
        if after.record != next || !same_snapshot(&after.snapshot, &current.file.metadata()?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(after)
    }

    pub(super) fn persist(
        &self,
        binding: MarkerBinding,
    ) -> Result<(RoutineDiscoveryMarker, AnchorObservation), RoutineDiscoveryError> {
        let verified = self.verify_continuity()?;
        let existed = verified
            .anchor
            .record
            .entries
            .contains_key(&binding.intent_id);
        if !existed && verified.anchor.record.entries.len() >= MAX_MARKERS {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let marker = self.persist_marker(binding, existed)?;
        if existed {
            self.recheck_continuity(&verified.anchor)?;
            return Ok((marker, verified.anchor));
        }
        let mut entries = verified.anchor.record.entries.clone();
        if entries
            .insert(marker.intent_id(), MarkerEvidence::from_record(&marker.0)?)
            .is_some()
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let after = self.publish_anchor(&verified.anchor, entries)?;
        Ok((marker, after))
    }

    pub(super) fn unlink_observed(
        &self,
        expected_anchor: &AnchorObservation,
        name: &CStr,
        expected: &MarkerRecord,
        observed: &File,
        snapshot: &Metadata,
    ) -> Result<AnchorObservation, RoutineDiscoveryError> {
        self.recheck_continuity(expected_anchor)?;
        let mut entries = expected_anchor.record.entries.clone();
        if entries.remove(&expected.binding.intent_id)
            != Some(MarkerEvidence::from_record(expected)?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.unlink_observed_marker(name, expected, observed, snapshot)?;
        self.publish_anchor(expected_anchor, entries)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn initialize_fresh(&self) -> Result<AnchorObservation, RoutineDiscoveryError> {
        // The only initializer is confined to an explicit isolated fresh
        // fixture. In addition to that authorization, never adopt a prior
        // namespace or markers. No current or previous owner calls this on
        // a missing ordinary read.
        if !self.collect_markers()?.is_empty() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let binding = self.anchor_binding()?;
        let mut file = self
            .installation_root
            .open_anchor(libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)?;
        self.installation_root.require_private_file(&file)?;
        let record = AnchorRecord {
            version: 1,
            file: MarkerFile::inspect(&file.metadata()?, self.dir.uid)?,
            binding,
            entries: BTreeMap::new(),
        };
        file.write_all(&record.encode()?)?;
        file.sync_all()?;
        self.installation_root.held.sync_all()?;
        let after = self.verify_continuity()?.anchor;
        if after.record != record || !same_snapshot(&after.snapshot, &file.metadata()?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(after)
    }
}
