//! Prepared, installation-local discovery of original Routine sources.
//! A marker is only a reason to investigate an exact store. It is never a
//! run record, a recovery receipt, permission to dispatch or cessation proof.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(any(unix, test, feature = "test-support"))]
use std::path::Path;

use serde::{Deserialize, Serialize};
use svode_core::runtime::identity::{CallerIdentity, RuntimeIdentity};
use svode_core::{
    git::{
        GitError,
        path::{RootMode, normalize_repo_relative},
    },
    routines::{
        RoutineStoreError,
        boot_witness::{PropertyOwnerBootWitness, RoutineBootWitness, RoutinePhysicalBootBinding},
        model::{
            RoutineActionType, RoutineExecutionOwner, RoutineOwnerDescriptor, RoutineOwnerKind,
        },
        store_state::DatabaseIncarnation,
    },
};
#[cfg(any(unix, windows))]
use svode_core::{
    git::{
        access::{
            ACCESS_STORE_FILE, PreparedRoutineRepository, RepositoryAccessReason,
            RepositoryAccessState, RoutineClaimAttempt,
        },
        cli::GitCli,
    },
    routines::{
        automatic_admission::{
            AutomaticAdmission, MarkedAdmittedPropertyAction, MarkedRemoteAction,
            MarkedRemoteObservation, MarkedRemoteSubmission, MarkedRemoteSubmitted,
            PermittedPropertyAction, PrepareRemoteResult,
        },
        boot_witness::LocalBootObservation,
        model::{RoutineExecutionAgent, RoutineRunRecord},
        operational::{
            DiscoveryRunIdentity, NewAdmittedRoutineRun, RoutineRunChangeResult,
            clearance_pending::{
                MarkedAdmissionClearance, OtherRoutineClearanceEvidence, OtherRoutineMarker,
                RoutineClearanceBlocker, RoutineClearanceSource,
            },
            validate_admission,
        },
        store_state::{
            MarkedRemotePrepareStoreResult, MarkedRemoteResolveStoreResult, MarkedRoutineAdmission,
            MarkedRoutineAdmitResult, VerifiedDiscoveryStore,
        },
    },
};
use uuid::Uuid;

use super::{Folder, LocalOwner, LockedFile, StateDir, lock_ownership_transaction};
#[cfg(any(unix, windows))]
use super::{ProjectLease, instance_alive_locked, try_exclusive};
use crate::{
    identity::RuntimeHost, local::LocalError,
    routine_execution::boot_witness::RoutineBootRecoveryError,
};
#[cfg(any(unix, windows))]
use crate::{
    lifecycle::{Lifecycle, ObservedRoutineProtections, RoutineWorkProtection},
    project_runtime::ProjectRuntime,
    routine_execution::boot_witness::{
        observe_local_boot_session, resolve_registered_routine_source,
    },
};

#[path = "routine_discovery_native.rs"]
mod native;
use native::{
    DirectoryIdentity, DiscoveryDirectory, EntryAccess, MarkerFile, Principal, Snapshot,
    same_snapshot, snapshot, state_principal,
};
#[path = "routine_discovery_continuity.rs"]
mod continuity;
use continuity::{AnchorObservation, MAX_MARKERS};

const RESERVED_PREFIX: &str = "routine-discovery-";
const PREFIX: &str = "routine-discovery-v1-";
const MAX_MARKER_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum RoutineDiscoveryError {
    #[error(transparent)]
    Ownership(#[from] LocalError),
    #[error(transparent)]
    Source(#[from] RoutineBootRecoveryError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("Cannot verify the immutable Routine discovery evidence")]
    Unverified,
    #[error("Cannot access Routine discovery evidence: {0}")]
    Io(#[from] io::Error),
}

/// Read-only diagnostic observation, never a discovery inventory or a
/// recovery/admission credential. `None` means even the currently visible
/// reserved marker records could not all be read; `Some(empty)` without
/// continuity is not proof that no original marker existed.
#[cfg(any(unix, windows))]
pub struct RoutineDiscoveryDiagnostics {
    pub continuity_verified: bool,
    pub observed_intent_ids: Option<Vec<Uuid>>,
}

/// Host-generated identity of one intended admission; exact retries use the
/// same intent, and no request or persisted record can construct one.
#[cfg(any(unix, windows))]
pub struct RoutineDiscoveryIntent(Uuid);

#[cfg(any(unix, windows))]
impl RoutineDiscoveryIntent {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn id(&self) -> Uuid {
        self.0
    }
}

/// Discovery evidence returned only by the accepting owner's verified
/// namespace. Its original source may no longer be registered or accessible.
#[derive(PartialEq, Eq)]
pub struct RoutineDiscoveryMarker(MarkerRecord);

/// Non-persistable observation of the exact installation anchor and set.
#[cfg(any(unix, windows))]
pub(crate) struct RoutineDiscoveryCut(AnchorObservation);

/// Borrowed only while the same owner transaction retains the verified
/// complete cut. The startup admission recheck can reuse it, rather than
/// trying to acquire the native transaction already held by this reader.
#[cfg(any(unix, windows))]
pub(crate) struct HeldRoutineDiscovery<'a> {
    owner: &'a LocalOwner,
    inventory: &'a continuity::VerifiedInventory,
    _transaction: &'a LockedFile,
}

#[cfg(any(unix, windows))]
impl HeldRoutineDiscovery<'_> {
    pub(crate) fn matches_anchor(
        &self,
        owner: &LocalOwner,
        original: &RoutineDiscoveryCut,
    ) -> bool {
        std::sync::Arc::ptr_eq(&self.owner.0, &owner.0)
            && original.0.same_incarnation(&self.inventory.anchor).is_ok()
    }

    pub(crate) fn markers(&self) -> &[RoutineDiscoveryMarker] {
        &self.inventory.markers
    }
}

// A single borrow lifetime for the existing transaction recheck. Rust
// cannot generalize the separate reference/object lifetimes of a bare
// &dyn Fn in a Send lending async closure; no effect or ownership lives here.
#[cfg(any(unix, windows))]
struct MarkedStoreRecheck<'a>(&'a (dyn Fn() -> Result<(), RoutineStoreError> + Sync + 'a));

/// Only a current startup inventory's original anchor and local boot
/// observation can open the historical counterpart of the marked store.
#[cfg(any(unix, windows))]
struct PriorRecoveryBoot<'a> {
    anchor: &'a RoutineDiscoveryCut,
    #[cfg(unix)]
    observation: LocalBootObservation,
    witness: &'a std::sync::Mutex<Option<RoutineBootWitness>>,
    observe: &'a (dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    // Optional complete-driver diagnostic latch. Namespace/anchor failures
    // are global unknown, unlike an individual old-owner or SQL refusal.
    on_inventory_unknown: Option<&'a (dyn Fn() + Sync)>,
}

#[cfg(any(unix, windows))]
impl RoutineDiscoveryCut {
    pub(crate) fn same_incarnation(&self, other: &Self) -> Result<(), RoutineDiscoveryError> {
        self.0.same_incarnation(&other.0)
    }
}

impl RoutineDiscoveryMarker {
    pub fn intent_id(&self) -> Uuid {
        self.0.binding.intent_id
    }
    #[cfg(any(unix, windows))]
    pub fn project_id(&self) -> &str {
        &self.0.binding.project_id
    }
    #[cfg(any(unix, windows))]
    pub fn routine_id(&self) -> &str {
        &self.0.binding.routine_id
    }
    #[cfg(any(unix, windows))]
    pub fn routine_run_id(&self) -> &str {
        &self.0.binding.routine_run_id
    }
    #[cfg(any(unix, windows))]
    pub fn owner(&self) -> &RoutineOwnerDescriptor {
        &self.0.binding.owner
    }
    #[cfg(any(unix, windows))]
    pub fn runtime(&self) -> RoutineExecutionOwner {
        self.0.binding.runtime
    }
    #[cfg(any(unix, windows))]
    pub fn action(&self) -> RoutineActionType {
        self.0.binding.action
    }
    #[cfg(any(unix, windows))]
    pub fn execution_scope_id(&self) -> Option<Uuid> {
        self.0.binding.execution_scope_id
    }
    #[cfg(any(unix, windows))]
    pub fn property_owner_boot_witness(&self) -> Option<&PropertyOwnerBootWitness> {
        self.0.binding.property_owner_boot_witness.as_deref()
    }
    #[cfg(any(unix, windows))]
    pub fn physical_binding(&self) -> &RoutinePhysicalBootBinding {
        &self.0.binding.physical
    }
    #[cfg(any(unix, windows))]
    pub fn database_incarnation(&self) -> DatabaseIncarnation {
        self.0.binding.database
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkerBinding {
    intent_id: Uuid,
    project_id: String,
    routine_id: String,
    routine_run_id: String,
    owner: RoutineOwnerDescriptor,
    runtime: RoutineExecutionOwner,
    action: RoutineActionType,
    execution_scope_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    property_owner_boot_witness: Option<Box<PropertyOwnerBootWitness>>,
    physical: RoutinePhysicalBootBinding,
    database: DatabaseIncarnation,
}

impl MarkerBinding {
    fn valid(
        &self,
        installation: Folder,
        namespace: Folder,
        machine: Uuid,
        account: CallerIdentity,
    ) -> bool {
        let valid_id = |id: &str| {
            !id.is_empty()
                && id.len() <= 512
                && id.trim() == id
                && id != "."
                && id != ".."
                && !id.contains(['/', '\\'])
                && !id.chars().any(char::is_control)
        };
        let owner_path_valid = match self.owner.kind {
            RoutineOwnerKind::Collection => {
                normalize_repo_relative(&self.owner.owner_path, RootMode::Reject)
                    .is_ok_and(|normalized| normalized == self.owner.owner_path)
            }
            _ => self.owner.owner_path == ".",
        };
        !self.intent_id.is_nil()
            && valid_id(&self.project_id)
            && valid_id(&self.routine_id)
            && valid_id(&self.routine_run_id)
            && valid_id(&self.owner.space_id)
            && owner_path_valid
            && !self.runtime.machine_id.is_nil()
            && self.runtime.machine_id == machine
            && !self.runtime.instance_id.is_nil()
            && match (self.action, self.execution_scope_id) {
                (RoutineActionType::RunAgent, Some(id)) => !id.is_nil(),
                (RoutineActionType::UpdateProperties, None) => true,
                _ => false,
            }
            && self
                .property_owner_boot_witness
                .as_ref()
                .is_none_or(|witness| {
                    witness.matches_marker(
                        self.intent_id,
                        &self.project_id,
                        &self.owner,
                        self.runtime,
                        &self.routine_id,
                        &self.routine_run_id,
                        self.action,
                        account,
                        &self.physical,
                    ) && self.execution_scope_id.is_none()
                })
            && self.database.is_complete_for_discovery()
            && self
                .physical
                .matches_installation(&installation.lock_name(), &namespace.lock_name())
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkerRecord {
    version: u8,
    file: MarkerFile,
    binding: MarkerBinding,
}

fn encode(record: &MarkerRecord) -> Result<Vec<u8>, RoutineDiscoveryError> {
    let bytes = serde_json::to_vec(record).map_err(|_| RoutineDiscoveryError::Unverified)?;
    if bytes.len() > MAX_MARKER_BYTES {
        return Err(RoutineDiscoveryError::Unverified);
    }
    Ok(bytes)
}

fn marker_name(intent: Uuid) -> CString {
    CString::new(format!("{PREFIX}{intent}")).expect("canonical UUID has no NUL")
}

struct Namespace {
    dir: StateDir,
    held: DiscoveryDirectory,
    installation: Folder,
    installation_root: DiscoveryDirectory,
    identity: Folder,
    machine: Uuid,
    account: CallerIdentity,
}

impl Namespace {
    fn valid_binding(&self, binding: &MarkerBinding) -> bool {
        binding.valid(self.installation, self.identity, self.machine, self.account)
    }

    fn open_entry(&self, name: &CStr, access: EntryAccess) -> Result<File, RoutineDiscoveryError> {
        self.held.open_entry(name, access)
    }

    fn require_private_permissions(&self, file: &File) -> Result<(), RoutineDiscoveryError> {
        self.held.require_private_file(file)
    }

    fn read(
        &self,
        name: &CStr,
        writable: bool,
    ) -> Result<(MarkerRecord, File), RoutineDiscoveryError> {
        let mut file = self.open_entry(
            name,
            if writable {
                EntryAccess::Edit
            } else {
                EntryAccess::Observe
            },
        )?;
        let before = snapshot(&file)?;
        self.require_private_permissions(&file)?;
        let identity = MarkerFile::inspect(&before, &self.held.principal)?;
        if before.len() == 0 || before.len() > MAX_MARKER_BYTES as u64 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take((MAX_MARKER_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        let record: MarkerRecord =
            serde_json::from_slice(&bytes).map_err(|_| RoutineDiscoveryError::Unverified)?;
        // The encoding is written only by this owner. Canonical readback
        // additionally rejects ignored/duplicate nested fields and
        // noncanonical UUIDs, even when the existing domain serde types
        // are deliberately tolerant of their legacy representations.
        if record.version != 1
            || record.file != identity
            || !self.valid_binding(&record.binding)
            || marker_name(record.binding.intent_id).as_c_str() != name
            || encode(&record)? != bytes
            || !same_snapshot(&before, &snapshot(&file)?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let current = self.open_entry(name, EntryAccess::Observe)?;
        self.require_private_permissions(&current)?;
        if !same_snapshot(&before, &snapshot(&current)?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok((record, file))
    }

    fn persist_marker(
        &self,
        binding: MarkerBinding,
        existed: bool,
    ) -> Result<RoutineDiscoveryMarker, RoutineDiscoveryError> {
        if !self.valid_binding(&binding) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        // Bound the binding before exclusive creation, not after making a
        // malformed marker that would need a separate recovery decision.
        if serde_json::to_vec(&binding)
            .map_err(|_| RoutineDiscoveryError::Unverified)?
            .len()
            > MAX_MARKER_BYTES / 2
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let name = marker_name(binding.intent_id);
        let record = if existed {
            // An idempotent retry must already be in the verified anchor;
            // a lost known marker is not permission to create it again.
            let (record, file) = self.read(&name, true)?;
            if record.binding != binding {
                return Err(RoutineDiscoveryError::Unverified);
            }
            file.sync_all()?;
            self.held.sync()?;
            let (readback, _) = self.read(&name, false)?;
            if readback != record {
                return Err(RoutineDiscoveryError::Unverified);
            }
            record
        } else {
            // Exclusive creation only. Unexpected existing data must not
            // be silently adopted into the previously verified set.
            let mut file = self.open_entry(&name, EntryAccess::Create)?;
            self.require_private_permissions(&file)?;
            let record = MarkerRecord {
                version: 1,
                file: MarkerFile::inspect(&snapshot(&file)?, &self.held.principal)?,
                binding,
            };
            file.write_all(&encode(&record)?)?;
            file.sync_all()?;
            self.held.sync()?;
            let (readback, _) = self.read(&name, false)?;
            if readback != record {
                return Err(RoutineDiscoveryError::Unverified);
            }
            record
        };
        Ok(RoutineDiscoveryMarker(record))
    }

    // Called only after the exact existing settled row was established
    // under this ownership transaction. The original read descriptor and
    // snapshot must still describe the canonical name in the held namespace.
    fn unlink_observed_marker(
        &self,
        name: &CStr,
        expected: &MarkerRecord,
        observed: &File,
        before: &Snapshot,
    ) -> Result<(), RoutineDiscoveryError> {
        let (current, current_file) = self.read(name, false)?;
        self.require_private_permissions(observed)?;
        if &current != expected
            || !same_snapshot(before, &snapshot(observed)?)
            || !same_snapshot(before, &snapshot(&current_file)?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.held.unlink_exact(name, observed, before)?;
        self.held.sync()?;
        if snapshot(observed)?.nlink() != 0
            || !matches!(self.open_entry(name, EntryAccess::Observe), Err(RoutineDiscoveryError::Io(error)) if error.kind() == io::ErrorKind::NotFound)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    fn collect_markers(&self) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        let before = self.held.snapshot()?;
        let names = self.held.names()?;
        let mut markers = Vec::with_capacity(names.len());
        for name in names {
            markers.push(RoutineDiscoveryMarker(self.read(&name, false)?.0));
        }
        if !same_snapshot(&before, &self.held.snapshot()?) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(markers)
    }
}

// Both native enumerators report every name before this single reserved-name policy.
fn collect_reserved_name(
    name: &[u8],
    result: &mut BTreeSet<CString>,
) -> Result<(), RoutineDiscoveryError> {
    if !name
        .get(..RESERVED_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_PREFIX.as_bytes()))
    {
        return Ok(());
    }
    let id = std::str::from_utf8(name)
        .ok()
        .and_then(|name| name.strip_prefix(PREFIX))
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(RoutineDiscoveryError::Unverified)?;
    if marker_name(id).as_bytes() != name
        || result.len() >= MAX_MARKERS
        || !result.insert(marker_name(id))
    {
        return Err(RoutineDiscoveryError::Unverified);
    }
    Ok(())
}

#[cfg(any(unix, windows))]
enum MarkedRemotePrepareResult {
    ClearancePending(Box<RoutineRunRecord>),
    Submit(Box<MarkedRemoteSubmission>),
    Refused(PrepareRemoteResult),
}

#[cfg(any(unix, windows))]
pub(crate) enum MarkedRemoteResolution {
    ClearancePending(Box<RoutineRunRecord>),
    Admitted(Box<MarkedRemoteAction>),
    PropertyAdmitted(Box<MarkedAdmittedPropertyAction>),
    Lost,
    Refused(PrepareRemoteResult),
    Unresolved(RepositoryAccessReason),
}

#[cfg(any(unix, windows))]
pub(crate) enum MarkedPropertySettlement<'a> {
    BeforeAction {
        action: Box<MarkedAdmittedPropertyAction>,
        detail: &'a str,
    },
    Permitted {
        permit: Box<PermittedPropertyAction>,
        outcome: Result<(), &'a str>,
    },
}

#[cfg(any(unix, windows))]
impl MarkerBinding {
    fn clearance_source(&self) -> RoutineClearanceSource<'_> {
        RoutineClearanceSource {
            project_id: &self.project_id,
            owner: &self.owner,
            routine_id: &self.routine_id,
            runtime: self.runtime,
            physical: &self.physical,
        }
    }

    fn related_routine(&self, source: &RoutineClearanceSource<'_>) -> bool {
        self.routine_id == source.routine_id
            && self.owner.owner_path == source.owner.owner_path
            && (&self.physical == source.physical
                || (self.project_id == source.project_id
                    && self.owner.space_id == source.owner.space_id))
    }

    fn discovery_identity(&self) -> DiscoveryRunIdentity<'_> {
        let binding = self;
        DiscoveryRunIdentity {
            project_id: &binding.project_id,
            owner: &binding.owner,
            routine_id: &binding.routine_id,
            run_id: &binding.routine_run_id,
            runtime: binding.runtime,
            action: binding.action,
            execution_scope_id: binding.execution_scope_id,
            physical: &binding.physical,
            property_owner_boot_witness: binding.property_owner_boot_witness.as_deref(),
        }
    }
}

#[cfg(any(unix, windows))]
fn relevant_clearance_markers<'a>(
    source: &RoutineClearanceSource<'_>,
    markers: &'a [RoutineDiscoveryMarker],
    excluded_intent: Option<Uuid>,
) -> Vec<OtherRoutineMarker<'a>> {
    markers
        .iter()
        .map(|marker| &marker.0.binding)
        .filter(|binding| {
            Some(binding.intent_id) != excluded_intent && binding.related_routine(source)
        })
        .map(|binding| OtherRoutineMarker {
            intent_id: binding.intent_id,
            database: binding.database,
            identity: binding.discovery_identity(),
        })
        .collect()
}

#[cfg(any(unix, windows))]
fn retained_clearance_unknown(
    source: &RoutineClearanceSource<'_>,
    database: DatabaseIncarnation,
    retained: &ObservedRoutineProtections,
    markers: &[OtherRoutineMarker<'_>],
) -> bool {
    retained.is_unknown()
        || !retained.observed_marker_attempts_match(markers)
        || markers.iter().any(|other| {
            let id = &other.identity;
            other.database != database
                || id.physical != source.physical
                || id.project_id != source.project_id
                || id.owner != source.owner
                || id.runtime != source.runtime
        })
}

impl LocalOwner {
    fn discovery_transaction(
        &self,
        host: &RuntimeHost,
    ) -> Result<LockedFile, RoutineDiscoveryError> {
        let (dir, _, _) = self.verified_namespace(host, host.config_dir())?;
        // A discovery-only read must not create a transaction file in a
        // directory that no longer contains this owner's leases.
        Ok(lock_ownership_transaction(dir.lock_file("p", false)?)?)
    }

    fn checked_discovery_namespace(
        &self,
        host: &RuntimeHost,
        transaction: &LockedFile,
    ) -> Result<Namespace, RoutineDiscoveryError> {
        let (dir, installation, identity) = self.verified_namespace(host, host.config_dir())?;
        if !dir.matches_lock("p", transaction)? {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let (machine, account) = RuntimeIdentity::read_local(host.config_dir())
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        if machine.id != host.identity().machine.id || account != host.identity().owner() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let principal = state_principal(&dir);
        let installation_root = DiscoveryDirectory::open(
            host.config_dir(),
            installation,
            state_principal(&dir),
            false,
        )?;
        let held = DiscoveryDirectory::open(dir.directory(), identity, principal, true)?;
        Ok(Namespace {
            dir,
            held,
            installation,
            installation_root,
            identity,
            machine: machine.id,
            account,
        })
    }

    fn recheck_discovery_namespace(
        &self,
        host: &RuntimeHost,
        transaction: &LockedFile,
        namespace: &Namespace,
    ) -> Result<(), RoutineDiscoveryError> {
        let current = self.checked_discovery_namespace(host, transaction)?;
        if (
            current.installation,
            current.identity,
            current.machine,
            current.account,
        ) != (
            namespace.installation,
            namespace.identity,
            namespace.machine,
            namespace.account,
        ) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        namespace.held.verify()?;
        namespace.installation_root.verify()?;
        Ok(())
    }

    fn recheck_verified_discovery_namespace(
        &self,
        host: &RuntimeHost,
        transaction: &LockedFile,
        namespace: &Namespace,
        anchor: &AnchorObservation,
    ) -> Result<(), RoutineDiscoveryError> {
        self.recheck_discovery_namespace(host, transaction, namespace)?;
        namespace.recheck_continuity(anchor)
    }
}

#[cfg(any(unix, windows))]
impl LocalOwner {
    /// Read-only precondition for the installed prepared client route.
    /// Full continuity verification remains the elected startup owner's job.
    #[cfg(any(unix, windows))]
    pub(crate) fn require_existing_discovery_anchor(
        config: &Path,
    ) -> Result<(), RoutineDiscoveryError> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = config.join(std::ffi::OsStr::from_bytes(
                continuity::ANCHOR_NAME.to_bytes(),
            ));
            let metadata = std::fs::symlink_metadata(&path)?;
            // SAFETY: effective OS account; no pointer arguments.
            if !metadata.is_file()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o7077 != 0
                || metadata.nlink() != 1
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
                FILE_SHARE_WRITE, READ_CONTROL,
            };
            let name = continuity::ANCHOR_NAME
                .to_str()
                .map_err(|_| RoutineDiscoveryError::Unverified)?;
            let path = config.join(name);
            let owner = crate::local::platform::discovery::current_owner_sid()?;
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?;
            crate::local::platform::discovery::verify_private_file(&file, &path, &owner)?;
            Ok(())
        }
    }

    #[cfg(any(unix, windows))]
    pub(super) fn require_initial_anchor_absent(
        config: &Path,
    ) -> Result<(), RoutineDiscoveryError> {
        let name = continuity::ANCHOR_NAME
            .to_str()
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        let path = config.join(name);
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
            Ok(_) => Err(RoutineDiscoveryError::Unverified),
        }
    }

    /// Only the explicit first-open operation calls this with the actual
    /// startup transaction and complete held native project claims.
    #[cfg(any(unix, windows))]
    pub(crate) fn initialize_first_owned_discovery(
        &self,
        host: &RuntimeHost,
        startup: &super::LocalStartup,
        project_keys: impl IntoIterator<Item = String>,
    ) -> Result<(), RoutineDiscoveryError> {
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        if startup.dir.physical_folder()? != namespace.identity
            || !namespace.dir.matches_lock("start", &startup._lock)?
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut expected = BTreeSet::from([
            "start".to_owned(),
            "d".to_owned(),
            "p".to_owned(),
            super::instance_file(self.identity().instance_id),
        ]);
        #[cfg(unix)]
        expected.extend(project_keys);
        #[cfg(windows)]
        for key in project_keys {
            expected.insert(format!("{key}.owner"));
            expected.insert(key);
        }
        let actual = std::fs::read_dir(namespace.dir.directory())?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("unknown owner evidence"))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        if actual != expected {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let anchor = namespace.initialize_fresh()?;
        self.recheck_verified_discovery_namespace(host, &transaction, &namespace, &anchor)
    }

    /// Windows isolated prepared fixtures only. The current startup
    /// transaction, complete native claim set and each separately protected
    /// owner-record sibling must all agree; unknown evidence never creates
    /// an anchor. Installed first-open remains a separate, unselected route.
    #[cfg(all(windows, any(test, feature = "test-support")))]
    pub(crate) fn initialize_fresh_owned_discovery_for_test(
        &self,
        host: &RuntimeHost,
        startup: &super::LocalStartup,
        projects: &[(&Path, &ProjectLease)],
        recheck_sources: impl Fn() -> Result<(), RoutineDiscoveryError>,
    ) -> Result<(), RoutineDiscoveryError> {
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        if startup.dir.physical_folder()? != namespace.identity
            || !namespace.dir.matches_lock("start", &startup._lock)?
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut expected = BTreeSet::from([
            "start".to_owned(),
            "d".to_owned(),
            "p".to_owned(),
            super::instance_file(self.identity().instance_id),
        ]);
        for (_, lease) in projects {
            let name = lease._claim.folder.lock_name();
            if !expected.insert(format!("{name}.owner")) || !expected.insert(name) {
                return Err(RoutineDiscoveryError::Unverified);
            }
        }
        let check = || -> Result<(), RoutineDiscoveryError> {
            self.recheck_discovery_namespace(host, &transaction, &namespace)?;
            if !namespace.dir.matches_lock("start", &startup._lock)? {
                return Err(RoutineDiscoveryError::Unverified);
            }
            for (project, lease) in projects {
                lease.validate(project)?;
                let claim = &lease._claim;
                let name = claim.folder.lock_name();
                if !std::sync::Arc::ptr_eq(&claim._instance, &self.0)
                    || !namespace.dir.matches_lock(&name, &claim._file)?
                    || self.read_owner(&claim._file, &name, project)? != self.identity()
                {
                    return Err(RoutineDiscoveryError::Unverified);
                }
            }
            let actual = std::fs::read_dir(namespace.dir.directory())?
                .map(|entry| {
                    entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| io::Error::other("unknown owner evidence"))
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            if actual != expected {
                return Err(RoutineDiscoveryError::Unverified);
            }
            recheck_sources()
        };
        check()?;
        let anchor = namespace.initialize_fresh()?;
        check()?;
        self.recheck_verified_discovery_namespace(host, &transaction, &namespace, &anchor)
    }

    /// Isolated fresh fixture only (including the server dev-dependency).
    /// Not compiled into an ordinary production runtime.
    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub fn initialize_fresh_routine_discovery_for_test(
        &self,
        host: &RuntimeHost,
    ) -> Result<(), RoutineDiscoveryError> {
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        // Called only by fresh isolated prepared fixtures before project
        // claims. Reject prior owner/claim evidence even in that fixture.
        let expected = BTreeSet::from([
            "d".to_owned(),
            "p".to_owned(),
            super::instance_file(self.identity().instance_id),
        ]);
        let actual = std::fs::read_dir(namespace.dir.directory())?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("unknown owner evidence"))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        if actual != expected {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let anchor = namespace.initialize_fresh()?;
        self.recheck_verified_discovery_namespace(host, &transaction, &namespace, &anchor)
    }

    /// Store the original claimed, registered source before durable
    /// admission. This prepared operation neither admits the run nor
    /// starts execution. The caller must already have the protected pool.
    pub async fn prepare_routine_discovery(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        intent: &RoutineDiscoveryIntent,
        run: &NewAdmittedRoutineRun<'_>,
    ) -> Result<RoutineDiscoveryMarker, RoutineDiscoveryError> {
        self.prepare_discovery_marker(host, lease, runtime, intent, run, None)
            .await
    }

    pub(crate) async fn prepare_routine_discovery_at_incarnation(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        intent: &RoutineDiscoveryIntent,
        run: &NewAdmittedRoutineRun<'_>,
        expected_database: DatabaseIncarnation,
        protection: &RoutineWorkProtection,
    ) -> Result<RoutineDiscoveryMarker, RoutineDiscoveryError> {
        self.prepare_discovery_marker(
            host,
            lease,
            runtime,
            intent,
            run,
            Some((expected_database, protection)),
        )
        .await
    }

    async fn prepare_discovery_marker(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        intent: &RoutineDiscoveryIntent,
        run: &NewAdmittedRoutineRun<'_>,
        retained: Option<(DatabaseIncarnation, &RoutineWorkProtection)>,
    ) -> Result<RoutineDiscoveryMarker, RoutineDiscoveryError> {
        validate_admission(run)?;
        let admission = run.admission;
        if admission.runtime.instance_id != host.identity().instance_id
            || admission.runtime.machine_id != host.identity().machine.id
            || (matches!(admission.executor, RoutineExecutionAgent::Agent { .. })
                && admission.execution_scope_id.is_none())
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let observe = || -> Result<_, RoutineDiscoveryError> {
            let (source, physical) = resolve_registered_routine_source(
                host,
                self,
                lease,
                &admission.project_id,
                admission.runtime.machine_id,
                &admission.owner,
            )?;
            if !runtime.routines().is_protected()
                || !runtime.owns_project_lease(&source.project_path, lease)
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            if let Some(witness) = admission.property_owner_boot_witness.as_deref() {
                if !witness.matches_marker(
                    intent.id(),
                    &admission.project_id,
                    &admission.owner,
                    admission.runtime,
                    run.routine_id,
                    run.routine_run_id,
                    run.definition.action.kind(),
                    host.identity().owner(),
                    &physical,
                ) || !witness.matches_current(
                    admission.runtime,
                    host.identity().owner(),
                    &physical,
                    observe_local_boot_session(host).map_err(RoutineBootRecoveryError::from)?,
                ) {
                    return Err(RoutineDiscoveryError::Unverified);
                }
            }
            Ok((source, physical))
        };
        let (source, physical) = observe()?;
        let store = runtime.routines();
        let database = store
            .observe_verified_incarnation(&source.index_key, &source.space_path)
            .await?;
        if retained.is_some_and(|(expected, _)| expected != database) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let recheck_source = || -> Result<(), RoutineDiscoveryError> {
            let (current, current_physical) = observe()?;
            if current.index_key != source.index_key
                || current.space_path != source.space_path
                || current_physical != physical
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(())
        };
        let validated_binding = MarkerBinding {
            intent_id: intent.id(),
            project_id: admission.project_id.clone(),
            routine_id: run.routine_id.to_owned(),
            routine_run_id: run.routine_run_id.to_owned(),
            owner: admission.owner.clone(),
            runtime: admission.runtime,
            action: run.definition.action.kind(),
            execution_scope_id: admission.execution_scope_id,
            property_owner_boot_witness: admission.property_owner_boot_witness.clone(),
            physical: physical.clone(),
            database,
        };
        let marker = {
            let transaction = self.discovery_transaction(host)?;
            let namespace = self.checked_discovery_namespace(host, &transaction)?;
            recheck_source()?;
            // Retained protection crosses its monotonic marker-attempt
            // boundary under this same namespace owner, before persistence.
            // Unknown/failed persistence never restores BeforeAttempt.
            if retained.is_some_and(|(_, protection)| {
                !protection.begin_marker_attempt(lease, run, intent.id(), &physical, database)
            }) {
                return Err(RoutineDiscoveryError::Unverified);
            }
            let (marker, anchor) = namespace.persist(validated_binding)?;
            recheck_source()?;
            self.recheck_verified_discovery_namespace(host, &transaction, &namespace, &anchor)?;
            marker
        };
        // No asynchronous wait while holding the ownership transaction.
        // Reobserve the same protected pool/claim; failure leaves the
        // existing marker in place, without any permission to admit.
        if database
            != store
                .observe_verified_incarnation(&source.index_key, &source.space_path)
                .await?
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        recheck_source()?;
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        let (current, _) = namespace.read(&marker_name(intent.id()), false)?;
        if current != marker.0 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        recheck_source()?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        Ok(marker)
    }

    /// Re-resolve the exact protected store of this previously observed
    /// marker without reopening or accepting a new source.
    fn observe_marker_source(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
    ) -> Result<svode_core::routines::model::ResolvedRoutineOwner, RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        let (source, physical) = resolve_registered_routine_source(
            host,
            self,
            lease,
            &binding.project_id,
            binding.runtime.machine_id,
            &binding.owner,
        )?;
        if physical != binding.physical
            || !runtime.routines().is_protected()
            || !runtime.owns_project_lease(&source.project_path, lease)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(source)
    }

    fn try_discovery_transaction(
        &self,
        host: &RuntimeHost,
    ) -> Result<LockedFile, RoutineDiscoveryError> {
        let (dir, _, _) = self.verified_namespace(host, host.config_dir())?;
        let lock = dir.lock_file("p", false)?;
        if !try_exclusive(&lock)? {
            return Err(LocalError::OwnershipBusy.into());
        }
        Ok(LockedFile::new(lock))
    }

    fn verify_live_property_marker(
        &self,
        host: &RuntimeHost,
        marker: &RoutineDiscoveryMarker,
    ) -> Result<(), RoutineDiscoveryError> {
        if marker.action() != RoutineActionType::UpdateProperties {
            return Ok(());
        }
        let witness = marker
            .property_owner_boot_witness()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let current_runtime = RoutineExecutionOwner {
            machine_id: host.identity().machine.id,
            instance_id: host.identity().instance_id,
        };
        if !witness.matches_current(
            current_runtime,
            host.identity().owner(),
            marker.physical_binding(),
            observe_local_boot_session(host).map_err(RoutineBootRecoveryError::from)?,
        ) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    /// Check the still-current, original marker/DB/claim before the same
    /// already admitted marked execution can pass its scoped launch gate.
    pub(crate) async fn verify_routine_discovery(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
    ) -> Result<(), RoutineDiscoveryError> {
        self.verify_live_property_marker(host, marker)?;
        let source = self.observe_marker_source(host, lease, runtime, marker)?;
        let verified = runtime
            .routines()
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await?;
        if verified.incarnation() != marker.database_incarnation() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        self.verify_live_property_marker(host, marker)?;
        let current = self.observe_marker_source(host, lease, runtime, marker)?;
        if current.index_key != source.index_key || current.space_path != source.space_path {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let (observed, _) = namespace.read(&marker_name(marker.intent_id()), false)?;
        if observed != marker.0 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        verified.recheck_incarnation()?;
        self.verify_live_property_marker(host, marker)?;
        let current = self.observe_marker_source(host, lease, runtime, marker)?;
        if current.index_key != source.index_key || current.space_path != source.space_path {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        Ok(())
    }

    /// Exactly one prepared admission attempt with a durably observed
    /// marker. Only its own definite non-admission proof from this same
    /// verified store/transaction can clear this marker here. No generic
    /// deletion or absent-row recovery API is provided.
    pub(crate) async fn admit_marked_routine(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        request: &MarkedRoutineAdmission<'_>,
        protection: &RoutineWorkProtection,
        current_local_repository: Option<&PreparedRoutineRepository<'_>>,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<(MarkedRoutineAdmitResult, bool), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        let run = request.run()?;
        self.verify_marked_admission_binding(host, marker, &run)?;
        self.with_marked_admission(
            host,
            lease,
            runtime,
            marker,
            &run,
            protection,
            current_work,
            async |verified, evidence, check| {
                let check = check.0;
                let (result, no_effect) = verified
                    .admit_marked_routine(
                        binding.intent_id,
                        request,
                        evidence,
                        current_local_repository,
                        check,
                    )
                    .await?;
                let clear = if let Some(proof) = no_effect {
                    if !proof.matches(binding.database, binding.intent_id, request) {
                        return Err(RoutineDiscoveryError::Unverified);
                    }
                    true
                } else {
                    false
                };
                Ok((result, clear))
            },
        )
        .await
    }

    fn verify_marked_admission_binding(
        &self,
        host: &RuntimeHost,
        marker: &RoutineDiscoveryMarker,
        run: &NewAdmittedRoutineRun<'_>,
    ) -> Result<(), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        if binding.runtime.instance_id != host.identity().instance_id
            || binding.project_id != run.admission.project_id
            || binding.routine_id != run.routine_id
            || binding.routine_run_id != run.routine_run_id
            || binding.owner != run.admission.owner
            || binding.runtime != run.admission.runtime
            || binding.action != run.definition.action.kind()
            || binding.execution_scope_id != run.admission.execution_scope_id
            || binding.property_owner_boot_witness != run.admission.property_owner_boot_witness
            || (binding.action == RoutineActionType::UpdateProperties
                && binding.property_owner_boot_witness.is_none())
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    /// The single actual remote prepare/submit/resolve path for either
    /// protected automatic action. The accepted Work and marked source
    /// have already been established by the original action owner.
    pub(crate) async fn admit_marked_remote_routine(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        request: &AutomaticAdmission,
        repository: &PreparedRoutineRepository<'_>,
        protection: &RoutineWorkProtection,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<(MarkedRemoteResolution, bool), RoutineDiscoveryError> {
        let candidate = repository
            .prepare_candidate(
                request.routine_id(),
                request.run_key(),
                request.definition_fingerprint(),
                request.run()?.accepted_at.timestamp(),
            )
            .await?
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let verify_current = async || -> Result<(), RoutineDiscoveryError> {
            if !current_work() || !repository.verify_current(Some(&candidate)).await? {
                return Err(RoutineDiscoveryError::Unverified);
            }
            self.verify_routine_discovery(host, lease, runtime, marker)
                .await?;
            if !current_work() {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(())
        };
        verify_current().await?;
        let (prepared, cleared) = self
            .prepare_marked_remote_routine(
                host,
                lease,
                runtime,
                marker,
                request,
                &candidate,
                repository,
                protection,
                &current_work,
            )
            .await?;
        match prepared {
            MarkedRemotePrepareResult::ClearancePending(record) => {
                Ok((MarkedRemoteResolution::ClearancePending(record), cleared))
            }
            MarkedRemotePrepareResult::Refused(result) => {
                Ok((MarkedRemoteResolution::Refused(result), cleared))
            }
            MarkedRemotePrepareResult::Submit(submission) => {
                if cleared {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                verify_current().await?;
                let observation = submission.submit(repository).await?;
                verify_current().await?;
                match observation {
                    MarkedRemoteObservation::Unresolved(reason) => {
                        Ok((MarkedRemoteResolution::Unresolved(reason), false))
                    }
                    MarkedRemoteObservation::Conclusive(proof) => {
                        self.resolve_marked_remote_routine(
                            host,
                            lease,
                            runtime,
                            marker,
                            *proof,
                            repository,
                            &current_work,
                        )
                        .await
                    }
                }
            }
        }
    }

    async fn prepare_marked_remote_routine(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        request: &AutomaticAdmission,
        candidate: &RoutineClaimAttempt,
        repository: &PreparedRoutineRepository<'_>,
        protection: &RoutineWorkProtection,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<(MarkedRemotePrepareResult, bool), RoutineDiscoveryError> {
        let run = request.run()?;
        self.verify_marked_admission_binding(host, marker, &run)?;
        let binding = &marker.0.binding;
        self.with_marked_admission(
            host,
            lease,
            runtime,
            marker,
            &run,
            protection,
            current_work,
            async |verified, evidence, check| {
                let check = check.0;
                let current = || async {
                    check()?;
                    if !repository
                        .verify_current(Some(candidate))
                        .await
                        .map_err(|_| {
                            RoutineStoreError::General("remote repository evidence changed".into())
                        })?
                    {
                        return Err(RoutineStoreError::General(
                            "remote repository evidence changed".into(),
                        ));
                    }
                    check()
                };
                let result = verified
                    .prepare_marked_remote(
                        binding.intent_id,
                        request,
                        candidate,
                        repository,
                        evidence,
                        &current,
                    )
                    .await?;
                let (result, clear) = match result {
                    MarkedRemotePrepareStoreResult::Submit(submission) => {
                        (MarkedRemotePrepareResult::Submit(submission), false)
                    }
                    MarkedRemotePrepareStoreResult::ClearancePending { record, no_effect } => {
                        let clear = if let Some(proof) = no_effect {
                            if !proof.matches(
                                binding.database,
                                binding.intent_id,
                                request,
                                candidate,
                            ) {
                                return Err(RoutineDiscoveryError::Unverified);
                            }
                            true
                        } else {
                            false
                        };
                        (MarkedRemotePrepareResult::ClearancePending(record), clear)
                    }
                    MarkedRemotePrepareStoreResult::Refused { result, no_effect } => {
                        let clear = if let Some(proof) = no_effect {
                            if !proof.matches(
                                binding.database,
                                binding.intent_id,
                                request,
                                candidate,
                            ) {
                                return Err(RoutineDiscoveryError::Unverified);
                            }
                            true
                        } else {
                            false
                        };
                        (MarkedRemotePrepareResult::Refused(result), clear)
                    }
                };
                Ok((result, clear))
            },
        )
        .await
    }

    async fn resolve_marked_remote_routine(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        submitted: MarkedRemoteSubmitted,
        repository: &PreparedRoutineRepository<'_>,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<(MarkedRemoteResolution, bool), RoutineDiscoveryError> {
        self.verify_marked_admission_binding(host, marker, &submitted.request().run()?)?;
        let request = submitted.request().clone();
        let candidate = submitted.candidate().clone();
        let binding = &marker.0.binding;
        self.with_current_marked_store(
            host,
            lease,
            runtime,
            marker,
            current_work,
            async |verified, _markers, check| {
                let check = check.0;
                let current = || async {
                    check()?;
                    if !repository
                        .verify_current(Some(&candidate))
                        .await
                        .map_err(|_| {
                            RoutineStoreError::General("remote repository evidence changed".into())
                        })?
                    {
                        return Err(RoutineStoreError::General(
                            "remote repository evidence changed".into(),
                        ));
                    }
                    check()
                };
                let result = verified
                    .resolve_marked_remote(binding.intent_id, submitted, repository, &current)
                    .await?;
                Ok(match result {
                    MarkedRemoteResolveStoreResult::Admitted(action) => {
                        (MarkedRemoteResolution::Admitted(action), false)
                    }
                    MarkedRemoteResolveStoreResult::PropertyAdmitted(action) => {
                        (MarkedRemoteResolution::PropertyAdmitted(action), false)
                    }
                    MarkedRemoteResolveStoreResult::Lost(proof) => {
                        if !proof.matches_marker(binding.database, binding.intent_id, &request) {
                            return Err(RoutineDiscoveryError::Unverified);
                        }
                        (MarkedRemoteResolution::Lost, true)
                    }
                })
            },
        )
        .await
    }

    /// Observe other relevant markers and retained Work from the same
    /// transaction that will enter the existing core admission writer.
    /// The original candidate's opaque Work generation is required, not
    /// a caller's bool or a reconstructed run ID.
    /// Read the same actual clearance evidence as marked admission, but
    /// with no own candidate or write. The caller holds the ordinary
    /// verified store; keep its existing namespace transaction through
    /// the SQLite read and both exact source/protection rechecks.
    pub(crate) async fn current_routine_clearance_blocker(
        &self,
        host: &RuntimeHost,
        lifecycle: &Lifecycle,
        lease: &ProjectLease,
        project_root: &std::path::Path,
        source: RoutineClearanceSource<'_>,
        verified: &VerifiedDiscoveryStore<'_>,
        current: impl Fn(&HeldRoutineDiscovery<'_>) -> bool + Sync,
    ) -> Result<Option<RoutineClearanceBlocker>, RoutineDiscoveryError> {
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        let cut = HeldRoutineDiscovery {
            owner: self,
            inventory: &inventory,
            _transaction: &transaction,
        };
        let check = || {
            self.recheck_verified_discovery_namespace(
                host,
                &transaction,
                &namespace,
                &inventory.anchor,
            )?;
            if !current(&cut) {
                return Err(RoutineDiscoveryError::Unverified);
            }
            verified.recheck_incarnation()?;
            Ok(())
        };
        check()?;
        let database = verified.incarnation();
        let observe = || {
            lifecycle.observe_current_routine_protections(lease, project_root, &source, database)
        };
        let retained = observe().ok_or(RoutineDiscoveryError::Unverified)?;
        let works = retained.evidence();
        let markers = relevant_clearance_markers(&source, cut.markers(), None);
        let evidence = MarkedAdmissionClearance {
            source,
            retained_unknown: retained_clearance_unknown(&source, database, &retained, &markers),
            other: OtherRoutineClearanceEvidence {
                markers: &markers,
                retained_work: &works,
            },
        };
        let blocker = verified.clearance_admission_blocker(&evidence).await?;
        check()?;
        if !observe().is_some_and(|after| retained.same_as(&after)) {
            return Ok(Some(RoutineClearanceBlocker::Unknown));
        }
        Ok(blocker)
    }

    async fn with_marked_admission<T>(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        run: &NewAdmittedRoutineRun<'_>,
        protection: &RoutineWorkProtection,
        current_work: impl Fn() -> bool + Sync,
        operation: impl AsyncFnOnce(
            &VerifiedDiscoveryStore<'_>,
            &MarkedAdmissionClearance<'_>,
            MarkedStoreRecheck<'_>,
        ) -> Result<(T, bool), RoutineDiscoveryError>,
    ) -> Result<(T, bool), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        // Keep the existing owner transaction's relatively large async
        // state on the heap at this new admission boundary. Do not grow
        // every nested action/remote caller's stack by another copy.
        Box::pin(self.with_current_marked_store(
            host,
            lease,
            runtime,
            marker,
            current_work,
            async |verified, markers, check| {
                let check = check.0;
                let observe = || {
                    protection
                        .observe_other_routine_protections(
                            lease,
                            &binding.clearance_source(),
                            binding.database,
                            run,
                            binding.intent_id,
                        )
                        .ok_or(RoutineDiscoveryError::Unverified)
                };
                let retained = observe()?;
                let works = retained.evidence();
                let source = binding.clearance_source();
                let other_markers =
                    relevant_clearance_markers(&source, markers, Some(binding.intent_id));
                let retained_unknown = retained_clearance_unknown(
                    &source,
                    binding.database,
                    &retained,
                    &other_markers,
                );
                let evidence = MarkedAdmissionClearance {
                    source,
                    other: OtherRoutineClearanceEvidence {
                        markers: &other_markers,
                        retained_work: &works,
                    },
                    retained_unknown,
                };
                let recheck = || {
                    check()?;
                    if observe().is_ok_and(|after| retained.same_as(&after)) {
                        Ok(())
                    } else {
                        Err(RoutineStoreError::General(
                            "retained Routine clearance evidence changed".into(),
                        ))
                    }
                };
                let result = operation(verified, &evidence, MarkedStoreRecheck(&recheck)).await?;
                recheck()?;
                Ok(result)
            },
        ))
        .await
    }

    /// Use the *same* marked store/namespace owner for admission, permit
    /// and exact property settlement. Only its specific operations derive
    /// clearance; no arbitrary marker deletion is exposed.
    async fn with_current_marked_store<T>(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        current_work: impl Fn() -> bool + Sync,
        operation: impl AsyncFnOnce(
            &VerifiedDiscoveryStore<'_>,
            &[RoutineDiscoveryMarker],
            MarkedStoreRecheck<'_>,
        ) -> Result<(T, bool), RoutineDiscoveryError>,
    ) -> Result<(T, bool), RoutineDiscoveryError> {
        self.with_verified_marked_store(host, lease, runtime, marker, None, current_work, operation)
            .await
    }

    /// Prior recovery reuses this exact marked store/namespace transaction,
    /// never the current owner's live Work or another clearing registry.
    async fn with_verified_marked_store<T>(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        prior_boot: Option<PriorRecoveryBoot<'_>>,
        current_work: impl Fn() -> bool + Sync,
        operation: impl AsyncFnOnce(
            &VerifiedDiscoveryStore<'_>,
            &[RoutineDiscoveryMarker],
            MarkedStoreRecheck<'_>,
        ) -> Result<(T, bool), RoutineDiscoveryError>,
    ) -> Result<(T, bool), RoutineDiscoveryError> {
        self.with_verified_marked_store_then(
            host,
            lease,
            runtime,
            marker,
            prior_boot,
            current_work,
            operation,
            || Ok(()),
        )
        .await
    }

    /// Keep the same store and namespace transaction through the final
    /// positive clearance callback. It is not called for a retained marker,
    /// unknown outcome, failed recheck or absent marker.
    async fn with_verified_marked_store_then<T>(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        prior_boot: Option<PriorRecoveryBoot<'_>>,
        current_work: impl Fn() -> bool + Sync,
        operation: impl AsyncFnOnce(
            &VerifiedDiscoveryStore<'_>,
            &[RoutineDiscoveryMarker],
            MarkedStoreRecheck<'_>,
        ) -> Result<(T, bool), RoutineDiscoveryError>,
        after_clear: impl FnOnce() -> Result<(), RoutineDiscoveryError> + Send,
    ) -> Result<(T, bool), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        if (binding.runtime.instance_id == host.identity().instance_id) == prior_boot.is_some() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        if prior_boot.is_none() {
            self.verify_live_property_marker(host, marker)?;
        }
        let source = self.observe_marker_source(host, lease, runtime, marker)?;
        let verified = if prior_boot.is_some() {
            runtime
                .routines()
                .hold_startup_discovery_store(&source.index_key, &source.space_path)
                .await?
        } else {
            runtime
                .routines()
                .hold_verified_discovery_store(&source.index_key, &source.space_path)
                .await?
        };
        if verified.incarnation() != binding.database {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let recheck = || -> Result<(), RoutineDiscoveryError> {
            if prior_boot.is_none() {
                self.verify_live_property_marker(host, marker)?;
            }
            let current = self.observe_marker_source(host, lease, runtime, marker)?;
            if current.index_key != source.index_key
                || current.space_path != source.space_path
                || !current_work()
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            verified.recheck_incarnation()?;
            Ok(())
        };

        // As for exact settled-row clearance, retain the same cache
        // generation and descriptor ownership transaction across the
        // atomic admission and any permitted marker removal.
        let inventory_error = |error| {
            if let Some(notify) = prior_boot
                .as_ref()
                .and_then(|prior| prior.on_inventory_unknown)
            {
                notify();
            }
            error
        };
        let transaction = self
            .try_discovery_transaction(host)
            .map_err(inventory_error)?;
        let namespace = self
            .checked_discovery_namespace(host, &transaction)
            .map_err(inventory_error)?;
        let inventory = namespace.verify_continuity().map_err(inventory_error)?;
        if let Some(prior) = &prior_boot
            && prior.on_inventory_unknown.is_some()
        {
            // The complete driver selects each marker from a fresh exact
            // snapshot, not just the anchor's durable file incarnation.
            // Reprove that set inside the same namespace transaction before
            // any row write; the subsequent checked effect owns its update.
            prior
                .anchor
                .0
                .same_as(&inventory.anchor)
                .map_err(inventory_error)?;
        }
        // The same native ownership transaction is already held. Calling
        // LocalOwner::instance_alive here would reacquire it and deadlock.
        let recheck_prior_owner = || -> Result<(), RoutineDiscoveryError> {
            if let Some(prior) = &prior_boot {
                prior
                    .anchor
                    .0
                    .same_incarnation(&inventory.anchor)
                    .map_err(inventory_error)?;
                if instance_alive_locked(&namespace.dir, binding.runtime.instance_id)? {
                    return Err(RoutineBootRecoveryError::OldOwnerLive.into());
                }
                let observation = (prior.observe)()?;
                #[cfg(unix)]
                if observation != prior.observation {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                if let Some(witness) = &*prior.witness.lock().unwrap() {
                    if !witness.prior_boot_ended_by(observation) {
                        return Err(RoutineDiscoveryError::Unverified);
                    }
                } else if cfg!(windows)
                    && binding.action == RoutineActionType::UpdateProperties
                    && !binding
                        .property_owner_boot_witness
                        .as_ref()
                        .is_some_and(|witness| {
                            witness.matches_prior_owner(&binding.physical, observation)
                        })
                {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                // Before reading the exact ACP row/remote intent, an old
                // owner's absent lock is not process cessation evidence.
            }
            Ok(())
        };
        recheck()?;
        recheck_prior_owner()?;
        let name = marker_name(binding.intent_id);
        let (current, observed) = namespace.read(&name, false).map_err(inventory_error)?;
        if current != marker.0 {
            return Err(inventory_error(RoutineDiscoveryError::Unverified));
        }
        let observed_snapshot = snapshot(&observed)
            .map_err(RoutineDiscoveryError::from)
            .map_err(inventory_error)?;
        let check = || {
            let check = || -> Result<(), RoutineDiscoveryError> {
                self.recheck_verified_discovery_namespace(
                    host,
                    &transaction,
                    &namespace,
                    &inventory.anchor,
                )
                .map_err(inventory_error)?;
                recheck()?;
                recheck_prior_owner()?;
                let (actual, file) = namespace.read(&name, false).map_err(inventory_error)?;
                if actual != current
                    || !same_snapshot(
                        &observed_snapshot,
                        &snapshot(&file)
                            .map_err(RoutineDiscoveryError::from)
                            .map_err(inventory_error)?,
                    )
                {
                    return Err(inventory_error(RoutineDiscoveryError::Unverified));
                }
                Ok(())
            };
            check().map_err(|_| {
                RoutineStoreError::General(
                    "prepared marked action evidence changed before the write".into(),
                )
            })
        };
        let (result, clear) =
            operation(&verified, &inventory.markers, MarkedStoreRecheck(&check)).await?;
        recheck()?;
        recheck_prior_owner()?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )
        .map_err(inventory_error)?;
        if clear {
            if let Some(prior) = &prior_boot
                && binding.action == RoutineActionType::RunAgent
                && prior.witness.lock().unwrap().is_none()
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            #[cfg(windows)]
            recheck_prior_owner()?;
            let after_anchor = namespace
                .unlink_observed(
                    &inventory.anchor,
                    &name,
                    &current,
                    &observed,
                    &observed_snapshot,
                )
                .map_err(inventory_error)?;
            recheck()?;
            self.recheck_verified_discovery_namespace(
                host,
                &transaction,
                &namespace,
                &after_anchor,
            )
            .map_err(inventory_error)?;
            #[cfg(windows)]
            recheck_prior_owner()?;
            after_clear()?;
            return Ok((result, true));
        }
        let (after, after_file) = namespace.read(&name, false).map_err(inventory_error)?;
        if after != current
            || !same_snapshot(
                &observed_snapshot,
                &snapshot(&after_file)
                    .map_err(RoutineDiscoveryError::from)
                    .map_err(inventory_error)?,
            )
        {
            return Err(inventory_error(RoutineDiscoveryError::Unverified));
        }
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )
        .map_err(inventory_error)?;
        Ok((result, false))
    }

    /// Definitive local no-send outcome under the same current marked
    /// store/namespace owner. The continuation never requests clearance,
    /// regardless of whether the terminal write applied or was read back.
    pub(crate) async fn record_live_marked_scoped_no_send(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        witness: &svode_core::process::execution_scope::ExecutionScopeWitness,
        settlement: &svode_core::routines::operational::RoutineScopedNoSendSettlement,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        let (result, _) = Box::pin(self.with_current_marked_store(
            host,
            lease,
            runtime,
            marker,
            current_work,
            async |verified, _markers, check| {
                let check = check.0;
                let result = verified
                    .record_marked_scoped_no_send(
                        &marker.0.binding.discovery_identity(),
                        witness,
                        settlement,
                        check,
                    )
                    .await?;
                Ok((result, false))
            },
        ))
        .await?;
        Ok(result)
    }

    /// Use the same retained marker and verified store for only the
    /// original ordinary ACP terminal receipt. Never select clearance.
    pub(crate) async fn record_live_marked_protocol_outcome(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        before: &RoutineRunRecord,
        observed_at: chrono::DateTime<chrono::Utc>,
        outcome: svode_core::routines::operational::RoutineProtocolOutcome,
        detail: &str,
        witness: &svode_core::process::execution_scope::ExecutionScopeWitness,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        let (result, _) = Box::pin(self.with_current_marked_store(
            host,
            lease,
            runtime,
            marker,
            current_work,
            async |verified, _markers, check| {
                let check = check.0;
                let result = verified
                    .record_marked_protocol_outcome(
                        &marker.0.binding.discovery_identity(),
                        before,
                        observed_at,
                        outcome,
                        detail,
                        witness,
                        check,
                    )
                    .await?;
                Ok((result, false))
            },
        ))
        .await?;
        Ok(result)
    }

    /// The actual marked ACP live scope release uses the existing guarded
    /// marker/store transaction. The positive native proof is essential to
    /// the only writer; an already released row alone is not that proof.
    pub(crate) async fn release_live_marked_acp_scope(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        before: &RoutineRunRecord,
        observed_at: chrono::DateTime<chrono::Utc>,
        witness: &svode_core::process::execution_scope::ExecutionScopeWitness,
        proof: &svode_core::process::execution_scope::ConfirmedExecutionCessation,
        current_work: impl Fn() -> bool + Sync + Send,
        release_work: impl FnOnce() -> Result<(), RoutineDiscoveryError> + Send,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        if !witness.is_same_generation(proof) {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        self.settle_live_marked_scope_then(
            host,
            lease,
            runtime,
            marker,
            before,
            observed_at,
            current_work,
            Some((witness, proof)),
            release_work,
        )
        .await
    }

    /// Complete the exact released snapshot and original marker with one
    /// owner. The production caller can only obtain a positive result from
    /// the actual native cessation writer above. Keep the same cache and
    /// namespace lock through the immediate Work release; there is no
    /// cancellable wait between verified marker clearance and that effect.
    async fn settle_live_marked_scope_then(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        before: &RoutineRunRecord,
        observed_at: chrono::DateTime<chrono::Utc>,
        current_work: impl Fn() -> bool + Sync + Send,
        native_release: Option<(
            &svode_core::process::execution_scope::ExecutionScopeWitness,
            &svode_core::process::execution_scope::ConfirmedExecutionCessation,
        )>,
        release_work: impl FnOnce() -> Result<(), RoutineDiscoveryError> + Send,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        let Some(admission) = &before.admission else {
            return Err(RoutineDiscoveryError::Unverified);
        };
        if binding.action != RoutineActionType::RunAgent
            || binding.runtime.instance_id != host.identity().instance_id
            || binding.runtime.machine_id != host.identity().machine.id
            || binding.runtime != admission.runtime
            || binding.project_id != admission.project_id
            || binding.owner != admission.owner
            || binding.routine_id != before.routine_id
            || binding.routine_run_id != before.routine_run_id
            || binding.execution_scope_id.is_none()
            || binding.execution_scope_id != admission.execution_scope_id
            || before.execution_scope.as_ref().map(|scope| scope.id) != binding.execution_scope_id
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        if before.terminal_status.is_none() {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        // Keep the terminal task's existing owner future Send: take the
        // exact native proof rather than a nested lending async callback.
        let settlement: std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<(RoutineRunChangeResult, bool), RoutineDiscoveryError>,
                    > + Send
                    + '_,
            >,
        > = Box::pin(self.with_verified_marked_store_then(
            host,
            lease,
            runtime,
            marker,
            None,
            current_work,
            async |verified, _markers, check| {
                let check = check.0;
                let result = match native_release {
                    Some((witness, proof)) => {
                        verified
                            .release_marked_acp_scope_after_process_cessation(
                                &binding.discovery_identity(),
                                before,
                                observed_at,
                                witness,
                                proof,
                                check,
                            )
                            .await?
                    }
                    // Existing isolated post-verified fixture: read
                    // the exact already-released row, never write it.
                    #[cfg(any(test, feature = "test-support"))]
                    None => {
                        check()?;
                        RoutineRunChangeResult::Settled
                    }
                    #[cfg(not(any(test, feature = "test-support")))]
                    None => return Err(RoutineDiscoveryError::Unverified),
                };
                let released = match result {
                    RoutineRunChangeResult::Applied => {
                        Some(observed_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                    }
                    RoutineRunChangeResult::Settled => before.scope_cessation_at.clone(),
                    _ => return Ok((result, false)),
                };
                let expected = RoutineRunRecord {
                    scope_cessation_at: released,
                    ..before.clone()
                };
                if expected.scope_cessation_at.is_none()
                    || expected.has_unreleased_execution_scope()
                    || !verified
                        .read_exact_matching_settlement(&binding.discovery_identity(), &expected)
                        .await?
                {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                check()?;
                Ok((result, true))
            },
            release_work,
        ));
        let (result, cleared) = settlement.await?;
        if matches!(
            result,
            RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
        ) && !cleared
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(result)
    }

    /// Isolated post-verified fixture only: exercise the same current
    /// released-row/marker/Work ordering with an already released exact row.
    /// This never writes a scope release or constructs native proof.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn clear_live_released_scope_for_test(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        released: &RoutineRunRecord,
        current_work: impl Fn() -> bool + Sync + Send,
        release_work: impl FnOnce() -> Result<(), RoutineDiscoveryError> + Send,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        self.settle_live_marked_scope_then(
            host,
            lease,
            runtime,
            marker,
            released,
            chrono::Utc::now(),
            current_work,
            None,
            release_work,
        )
        .await
    }

    /// Both prior action types share the same actual read-only claim
    /// observation. An absent admitted row is never itself a proof.
    async fn recover_prior_pending_remote(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        observation: LocalBootObservation,
        access: &RepositoryAccessState,
        cli: &GitCli,
        verified: &VerifiedDiscoveryStore<'_>,
        check: &(dyn Fn() -> Result<(), RoutineStoreError> + Sync),
        recheck_prior_boot: &(dyn Fn(&RoutineBootWitness) -> Result<(), RoutineStoreError> + Sync),
    ) -> Result<bool, RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        let exact = binding.discovery_identity();
        let source = self.observe_marker_source(host, lease, runtime, marker)?;
        let store = host.config_dir().join(ACCESS_STORE_FILE);
        let snapshot = access.snapshot(cli, &source.space_path, &store).await?;
        let Some(repository) =
            PreparedRoutineRepository::observe(access, cli, &source.space_path, &store, &snapshot)
                .await?
        else {
            return Ok(false);
        };
        if !repository
            .repository_path()
            .starts_with(&source.project_path)
            || !source.space_path.starts_with(repository.repository_path())
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let Some(proof) = verified
            .recover_marked_remote(
                marker.intent_id(),
                &exact,
                observation,
                &repository,
                check,
                recheck_prior_boot,
            )
            .await?
        else {
            return Ok(false);
        };
        if !proof.matches_marker(binding.database, binding.intent_id, &exact, observation) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        check()?;
        Ok(true)
    }

    /// Recover the exact original prior ACP marker. The startup gate has
    /// selected it from the anchored inventory, not from a requested run ID.
    /// A durable already-released row may complete interrupted clearance;
    /// the changed boot and ended old owner still need current proof.
    pub(crate) async fn recover_prior_marked_acp_after_boot(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        anchor: &RoutineDiscoveryCut,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
        current_startup: impl Fn() -> bool + Sync,
        on_inventory_unknown: Option<&(dyn Fn() + Sync)>,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        if marker.action() != RoutineActionType::RunAgent
            || marker.runtime().instance_id == host.identity().instance_id
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let observation = observe_boot()?;
        let witness = std::sync::Mutex::new(None::<RoutineBootWitness>);
        let recheck_prior_boot = |exact: &RoutineBootWitness| {
            let unavailable =
                || RoutineStoreError::General("prior ACP boot evidence changed".into());
            let mut retained = witness.lock().unwrap();
            #[cfg(unix)]
            let current = observation;
            #[cfg(windows)]
            let current = observe_boot().map_err(|_| unavailable())?;
            if retained.as_ref().is_some_and(|prior| prior != exact)
                || !exact.prior_boot_ended_by(current)
            {
                return Err(unavailable());
            }
            *retained = Some(exact.clone());
            Ok(())
        };
        let binding = &marker.0.binding;
        let exact = binding.discovery_identity();
        let (result, _) = self
            .with_verified_marked_store(
                host,
                lease,
                runtime,
                marker,
                Some(PriorRecoveryBoot {
                    anchor,
                    #[cfg(unix)]
                    observation,
                    witness: &witness,
                    observe: observe_boot,
                    on_inventory_unknown,
                }),
                current_startup,
                async |verified, _markers, check| {
                    let check = check.0;
                    let result = verified
                        .recover_marked_acp_after_boot(
                            &exact,
                            observation,
                            chrono::Utc::now(),
                            check,
                            &recheck_prior_boot,
                        )
                        .await?;
                    if result == RoutineRunChangeResult::NotFound
                        && let Some((access, cli)) = remote
                    {
                        if self
                            .recover_prior_pending_remote(
                                host,
                                lease,
                                runtime,
                                marker,
                                observation,
                                access,
                                cli,
                                verified,
                                check,
                                &recheck_prior_boot,
                            )
                            .await?
                        {
                            return Ok((RoutineRunChangeResult::Applied, true));
                        }
                        return Ok((result, false));
                    }
                    if matches!(
                        result,
                        RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
                    ) {
                        // No clear from a claimed result or absence. Re-read
                        // the exact definitive durable release using the same
                        // store owner and protect the final marker effect.
                        check()?;
                        if !verified.read_exact_settlement(&exact).await? {
                            return Err(RoutineDiscoveryError::Unverified);
                        }
                        check()?;
                        Ok((result, true))
                    } else {
                        Ok((result, false))
                    }
                },
            )
            .await?;
        Ok(result)
    }

    /// Only a prior witnessed property owner selected by the current
    /// anchored startup inventory can recover its exact admitted row or pending remote intent.
    pub(crate) async fn recover_prior_marked_property_after_boot(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        anchor: &RoutineDiscoveryCut,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
        current_startup: impl Fn() -> bool + Sync,
        on_inventory_unknown: Option<&(dyn Fn() + Sync)>,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        if marker.action() != RoutineActionType::UpdateProperties
            || marker.property_owner_boot_witness().is_none()
            || marker.runtime().instance_id == host.identity().instance_id
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let observation = observe_boot()?;
        let witness = std::sync::Mutex::new(None::<RoutineBootWitness>);
        let recheck_prior_boot = |exact: &RoutineBootWitness| {
            let unavailable =
                || RoutineStoreError::General("prior ACP boot evidence changed".into());
            let mut retained = witness.lock().unwrap();
            #[cfg(unix)]
            let current = observation;
            #[cfg(windows)]
            let current = observe_boot().map_err(|_| unavailable())?;
            if retained.as_ref().is_some_and(|prior| prior != exact)
                || !exact.prior_boot_ended_by(current)
            {
                return Err(unavailable());
            }
            *retained = Some(exact.clone());
            Ok(())
        };
        let exact = marker.0.binding.discovery_identity();
        let (result, _) = self
            .with_verified_marked_store(
                host,
                lease,
                runtime,
                marker,
                Some(PriorRecoveryBoot {
                    anchor,
                    #[cfg(unix)]
                    observation,
                    witness: &witness,
                    observe: observe_boot,
                    on_inventory_unknown,
                }),
                current_startup,
                async |verified, _markers, check| {
                    let check = check.0;
                    let result = verified
                        .recover_marked_property_after_boot(
                            &exact,
                            observation,
                            chrono::Utc::now(),
                            check,
                        )
                        .await?;
                    if result == RoutineRunChangeResult::NotFound
                        && let Some((access, cli)) = remote
                    {
                        if self
                            .recover_prior_pending_remote(
                                host,
                                lease,
                                runtime,
                                marker,
                                observation,
                                access,
                                cli,
                                verified,
                                check,
                                &recheck_prior_boot,
                            )
                            .await?
                        {
                            return Ok((RoutineRunChangeResult::Applied, true));
                        }
                        return Ok((result, false));
                    }
                    // The distinct startup writer has already re-read the
                    // exact positive terminal snapshot and ended owner lock.
                    // The ordinary property clearance predicate remains strict.
                    check()?;
                    Ok((
                        result,
                        matches!(
                            result,
                            RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
                        ),
                    ))
                },
            )
            .await?;
        Ok(result)
    }

    pub(crate) async fn permit_marked_property_action(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        action: MarkedAdmittedPropertyAction,
        repository: Option<&PreparedRoutineRepository<'_>>,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<Option<PermittedPropertyAction>, RoutineDiscoveryError> {
        let (permit, _) = self
            .with_current_marked_store(
                host,
                lease,
                runtime,
                marker,
                current_work,
                async |verified, _markers, check| {
                    let check = check.0;
                    Ok((
                        verified
                            .permit_marked_property_action(
                                marker.intent_id(),
                                action,
                                repository,
                                check,
                            )
                            .await?,
                        false,
                    ))
                },
            )
            .await?;
        Ok(permit)
    }

    pub(crate) async fn settle_marked_property_action(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
        settlement: MarkedPropertySettlement<'_>,
        repository: Option<&PreparedRoutineRepository<'_>>,
        current_work: impl Fn() -> bool + Sync,
    ) -> Result<(), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        if binding.action != RoutineActionType::UpdateProperties
            || binding.execution_scope_id.is_some()
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let (_, cleared) = self
            .with_current_marked_store(
                host,
                lease,
                runtime,
                marker,
                current_work,
                async |verified, _markers, check| {
                    let check = check.0;
                    let result = match settlement {
                        MarkedPropertySettlement::BeforeAction { action, detail } => {
                            verified
                                .fail_marked_property_action(
                                    binding.intent_id,
                                    *action,
                                    detail,
                                    repository,
                                    check,
                                )
                                .await?
                        }
                        MarkedPropertySettlement::Permitted { permit, outcome } => {
                            verified
                                .settle_marked_property_action(
                                    binding.intent_id,
                                    *permit,
                                    binding.runtime,
                                    outcome,
                                    repository,
                                    check,
                                )
                                .await?
                        }
                    };
                    if result != RoutineRunChangeResult::Applied
                        || !verified
                            .read_exact_settlement(&binding.discovery_identity())
                            .await?
                    {
                        return Err(RoutineDiscoveryError::Unverified);
                    }
                    check()?;
                    if let Some(repository) = repository {
                        if !repository
                            .verify_current(None)
                            .await
                            .map_err(|_| RoutineDiscoveryError::Unverified)?
                        {
                            return Err(RoutineDiscoveryError::Unverified);
                        }
                    }
                    check()?;
                    Ok(((), true))
                },
            )
            .await?;
        if !cleared {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    /// Clear only this opaque observed marker after confirming the exact
    /// immutable row is definitively settled (including independent ACP
    /// scope release). Neither absent evidence nor a terminal outcome
    /// alone can clear a marker. This prepared operation grants no dispatch
    /// authority from the marker's absence.
    pub async fn clear_settled_routine_discovery(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        marker: &RoutineDiscoveryMarker,
    ) -> Result<(), RoutineDiscoveryError> {
        let binding = &marker.0.binding;
        // Historic witnessed property actions belong to the separate
        // startup owner-loss proof, even with an ordinary terminal row.
        // A generic settled-row read does not prove the old boot/owner.
        if binding.property_owner_boot_witness.is_some()
            && binding.runtime.instance_id != host.identity().instance_id
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let observe = || self.observe_marker_source(host, lease, runtime, marker);
        let source = observe()?;
        // Acquire the existing per-key cache lock and ready space hold
        // before entering the namespace transaction; never wait for a
        // cache open/reconcile while holding that transaction.
        let store = runtime.routines();
        let verified = store
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await?;
        if verified.incarnation() != binding.database {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let recheck = || -> Result<(), RoutineDiscoveryError> {
            let current = observe()?;
            if current.index_key != source.index_key || current.space_path != source.space_path {
                return Err(RoutineDiscoveryError::Unverified);
            }
            verified.recheck_incarnation()?;
            Ok(())
        };

        // This path keeps the same namespace transaction over the read
        // snapshot. Acquire it without blocking a Tokio worker on an OS
        // lock while another async clearance owns it; busy is a refusal.
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        recheck()?;
        let name = marker_name(binding.intent_id);
        let (current, observed) = namespace.read(&name, false)?;
        if current != marker.0 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let observed_snapshot = snapshot(&observed)?;
        let exact = binding.discovery_identity();
        if !verified.read_exact_settlement(&exact).await? {
            return Err(RoutineDiscoveryError::Unverified);
        }
        recheck()?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        let after_anchor = namespace.unlink_observed(
            &inventory.anchor,
            &name,
            &current,
            &observed,
            &observed_snapshot,
        )?;
        recheck()?;
        self.recheck_verified_discovery_namespace(host, &transaction, &namespace, &after_anchor)?;
        Ok(())
    }

    /// Compatibility for the isolated unmarked property executor. Do
    /// not reconstruct a prepared marked handoff from its admitted row;
    /// absent inventory is not continuity evidence or production authority.
    /// Busy/unreadable evidence refuses without waiting behind a marked
    /// transaction that may itself be waiting for the SQLite writer.
    pub(crate) fn verify_unmarked_property_run(
        &self,
        host: &RuntimeHost,
        project_id: &str,
        run_id: &str,
    ) -> Result<(), RoutineDiscoveryError> {
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        if inventory
            .markers
            .iter()
            .any(|marker| marker.project_id() == project_id && marker.routine_run_id() == run_id)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    pub fn routine_discovery_diagnostics(
        &self,
        host: &RuntimeHost,
    ) -> Result<RoutineDiscoveryDiagnostics, RoutineDiscoveryError> {
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let strict = namespace.verify_continuity();
        if let Ok(inventory) = strict {
            self.recheck_verified_discovery_namespace(
                host,
                &transaction,
                &namespace,
                &inventory.anchor,
            )?;
            return Ok(RoutineDiscoveryDiagnostics {
                continuity_verified: true,
                observed_intent_ids: Some(
                    inventory
                        .markers
                        .iter()
                        .map(RoutineDiscoveryMarker::intent_id)
                        .collect(),
                ),
            });
        }
        let observed_intent_ids = namespace.collect_markers().ok().map(|markers| {
            markers
                .iter()
                .map(RoutineDiscoveryMarker::intent_id)
                .collect()
        });
        self.recheck_discovery_namespace(host, &transaction, &namespace)?;
        Ok(RoutineDiscoveryDiagnostics {
            continuity_verified: false,
            observed_intent_ids,
        })
    }

    /// Inspect every reserved marker, including sources no longer present
    /// in today's registry. Unknown evidence is an error, never an empty
    /// catalog. No marker is removed or used to reopen a project here.
    pub fn routine_discovery_inventory(
        &self,
        host: &RuntimeHost,
    ) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        Ok(self.read_discovery_cut(host)?.markers)
    }

    fn read_discovery_cut(
        &self,
        host: &RuntimeHost,
    ) -> Result<continuity::VerifiedInventory, RoutineDiscoveryError> {
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        Ok(inventory)
    }

    /// Enumerate prior markers together with the same verified anchor
    /// incarnation. Neither the caller nor a row supplies marker IDs.
    pub(crate) fn read_prior_recovery_inventory(
        &self,
        host: &RuntimeHost,
    ) -> Result<(RoutineDiscoveryCut, Vec<RoutineDiscoveryMarker>), RoutineDiscoveryError> {
        let inventory = self.read_discovery_cut(host)?;
        Ok((RoutineDiscoveryCut(inventory.anchor), inventory.markers))
    }

    /// Observe the actual complete anchored cut before any store read. The
    /// same original anchor descriptor remains held across the async read;
    /// no ownership transaction or additional SQLite descriptor is held.
    pub(crate) fn begin_routine_discovery_cut(
        &self,
        host: &RuntimeHost,
    ) -> Result<RoutineDiscoveryCut, RoutineDiscoveryError> {
        Ok(RoutineDiscoveryCut(self.read_discovery_cut(host)?.anchor))
    }

    /// Recheck current complete continuity, without waiting under the
    /// Lifecycle lock when an ordinary marked writer holds the transaction.
    /// Current-owner marker changes may advance this same anchor incarnation.
    pub(crate) fn try_reobserve_routine_discovery_cut(
        &self,
        host: &RuntimeHost,
        before: &RoutineDiscoveryCut,
    ) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        let transaction = self.try_discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        before.0.same_incarnation(&inventory.anchor)?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        Ok(inventory.markers)
    }

    /// Recheck the exact original anchor/marker set and keep its existing
    /// transaction through synchronous startup publication.
    pub(crate) fn finish_routine_discovery_cut<T>(
        &self,
        host: &RuntimeHost,
        before: &RoutineDiscoveryCut,
        observe: impl FnOnce(Vec<RoutineDiscoveryMarker>) -> Result<T, RoutineDiscoveryError>,
    ) -> Result<T, RoutineDiscoveryError> {
        let transaction = self.discovery_transaction(host)?;
        let namespace = self.checked_discovery_namespace(host, &transaction)?;
        let inventory = namespace.verify_continuity()?;
        before.0.same_as(&inventory.anchor)?;
        self.recheck_verified_discovery_namespace(
            host,
            &transaction,
            &namespace,
            &inventory.anchor,
        )?;
        observe(inventory.markers)
    }
}

#[cfg(all(test, unix))]
#[path = "routine_discovery_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "routine_discovery_windows_tests.rs"]
mod windows_tests;
