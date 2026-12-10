//! Installation-local integrity of the one existing discovery namespace.
//! This is not a second marker catalogue, recovery receipt or dispatch proof.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use svode_core::runtime::identity::CallerIdentity;

pub(super) const ANCHOR_NAME: &CStr = c"routine-discovery-integrity-v1";
pub(super) const MAX_MARKERS: usize = 4096;
const MAX_ANCHOR_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnchorBinding {
    installation: DirectoryIdentity,
    ownership: DirectoryIdentity,
    #[cfg(unix)]
    uid: Principal,
    #[cfg(windows)]
    owner_sid: Principal,
    machine: Uuid,
    account: CallerIdentity,
}

impl AnchorBinding {
    fn principal(&self) -> &Principal {
        #[cfg(unix)]
        {
            &self.uid
        }
        #[cfg(windows)]
        {
            &self.owner_sid
        }
    }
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
    snapshot: Snapshot,
}

impl AnchorObservation {
    pub(super) fn same_incarnation(&self, other: &Self) -> Result<(), RoutineDiscoveryError> {
        // The anchor content is allowed to advance through exact current
        // marker writes, but replacement or loss is not a continuation.
        if self.record.file != other.record.file
            || self.record.binding != other.record.binding
            || DiscoveryDirectory::require_observed_file(
                &self.file,
                self.record.binding.principal(),
            )? != self.record.file
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    pub(super) fn same_as(&self, other: &Self) -> Result<(), RoutineDiscoveryError> {
        if self.record != other.record
            || !same_snapshot(&self.snapshot, &snapshot(&self.file)?)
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
        self.held.verify()?;
        Ok(AnchorBinding {
            installation: self.installation_root.identity.clone(),
            ownership: self.held.identity.clone(),
            #[cfg(unix)]
            uid: self.held.principal,
            #[cfg(windows)]
            owner_sid: self.held.principal.clone(),
            machine: self.machine,
            account: self.account,
        })
    }

    fn read_anchor(&self, writable: bool) -> Result<AnchorObservation, RoutineDiscoveryError> {
        let binding = self.anchor_binding()?;
        let mut file = self.installation_root.open_entry(
            ANCHOR_NAME,
            if writable {
                EntryAccess::Edit
            } else {
                EntryAccess::Observe
            },
        )?;
        let before = snapshot(&file)?;
        self.installation_root.require_private_file(&file)?;
        let identity = MarkerFile::inspect(&before, &self.held.principal)?;
        if before.len() == 0 || before.len() > MAX_ANCHOR_BYTES as u64 {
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
            || !same_snapshot(&before, &snapshot(&file)?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let current = self
            .installation_root
            .open_entry(ANCHOR_NAME, EntryAccess::Observe)?;
        self.installation_root.require_private_file(&current)?;
        if !same_snapshot(&before, &snapshot(&current)?) || self.anchor_binding()? != binding {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(AnchorObservation {
            record,
            file,
            snapshot: before,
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
        self.installation_root.sync()?;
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
        if !same_snapshot(&current.snapshot, &snapshot(&current.file)?) {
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
        self.installation_root.sync()?;
        let after = self.verify_continuity()?.anchor;
        if after.record != next || !same_snapshot(&after.snapshot, &snapshot(&current.file)?) {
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
        snapshot: &Snapshot,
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

    #[cfg(any(unix, test, feature = "test-support"))]
    pub(super) fn initialize_fresh(&self) -> Result<AnchorObservation, RoutineDiscoveryError> {
        // Only an initial authorized namespace operation (or its isolated
        // fixture) can call the initializer. Never adopt prior markers;
        // ordinary continuity verification cannot invoke this on absence.
        if !self.collect_markers()?.is_empty() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let binding = self.anchor_binding()?;
        let mut file = self
            .installation_root
            .open_entry(ANCHOR_NAME, EntryAccess::Create)?;
        self.installation_root.require_private_file(&file)?;
        let record = AnchorRecord {
            version: 1,
            file: MarkerFile::inspect(&snapshot(&file)?, &self.held.principal)?,
            binding,
            entries: BTreeMap::new(),
        };
        file.write_all(&record.encode()?)?;
        file.sync_all()?;
        self.installation_root.sync()?;
        let after = self.verify_continuity()?.anchor;
        if after.record != record || !same_snapshot(&after.snapshot, &snapshot(&file)?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(after)
    }
}
