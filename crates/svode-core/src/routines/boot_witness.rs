//! Prepared local evidence for Routine recovery. A positive native boot
//! boundary is cessation evidence, not authority to settle or admit work.

use std::{fmt, num::NonZeroU64};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod property_owner;
pub use property_owner::PropertyOwnerBootWitness;

use super::model::{
    RoutineExecutionAgent, RoutineExecutionOwner, RoutineOwnerDescriptor, RoutineOwnerKind,
    RoutineRunAdmission, RoutineRunLaunch, RoutineRunRecord,
};

/// The immutable source of one admitted ACP run. These identifiers bind the
/// witness to its record; they are not proof of a physical folder or lease.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutineBootScope {
    pub project_id: String,
    pub owner: RoutineOwnerDescriptor,
    pub runtime: RoutineExecutionOwner,
    pub routine_id: String,
    pub routine_run_id: String,
    pub launch_id: String,
}

impl RoutineBootScope {
    pub(super) fn valid(&self) -> bool {
        !self.project_id.is_empty()
            && !self.owner.space_id.is_empty()
            && !self.owner.owner_path.is_empty()
            && (self.owner.kind == RoutineOwnerKind::Collection) == (self.owner.owner_path != ".")
            && !self.runtime.machine_id.is_nil()
            && !self.runtime.instance_id.is_nil()
            && !self.routine_id.is_empty()
            && !self.routine_run_id.is_empty()
            && !self.launch_id.is_empty()
    }

    pub(super) fn matches(
        &self,
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
        launch_id: Option<&str>,
    ) -> bool {
        self.valid()
            && matches!(admission.executor, RoutineExecutionAgent::Agent { .. })
            && self.project_id == admission.project_id
            && self.owner == admission.owner
            && self.runtime == admission.runtime
            && self.routine_id == routine_id
            && self.routine_run_id == routine_run_id
            && Some(self.launch_id.as_str()) == launch_id
    }
}

// Keep the platform in the evidence, not just in the reader. Windows
// supplies an elapsed-time sample, not a stable boot identifier.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "platform",
    content = "generation",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum BootSession {
    MacOs(Uuid),
    Linux(Uuid),
    WindowsUptime(NonZeroU64),
}

impl BootSession {
    fn valid(self) -> bool {
        match self {
            Self::MacOs(id) | Self::Linux(id) => !id.is_nil(),
            Self::WindowsUptime(_) => true,
        }
    }

    fn ended_by(self, current: Self) -> bool {
        if !self.valid() || !current.valid() {
            return false;
        }
        match (self, current) {
            (Self::MacOs(previous), Self::MacOs(now))
            | (Self::Linux(previous), Self::Linux(now)) => previous != now,
            (Self::WindowsUptime(previous), Self::WindowsUptime(now)) => now < previous,
            _ => false,
        }
    }

    // Only for re-observing an independently verified exact live owner.
    // A higher/equal Windows sample cannot identify any boot by itself.
    fn matches_live_reobservation(self, current: Self) -> bool {
        self.valid()
            && current.valid()
            && match (self, current) {
                (Self::WindowsUptime(previous), Self::WindowsUptime(now)) => now >= previous,
                // Unix observations are still stable exact boot UUIDs.
                _ => self == current,
            }
    }
}

/// A current observation, not deserializable or part of a request. Only the
/// accepting local host supplies this from its read-only native source.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LocalBootObservation {
    machine_id: Uuid,
    boot: BootSession,
}

impl fmt::Debug for LocalBootObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalBootObservation")
            .field("machine_id", &self.machine_id)
            .finish_non_exhaustive()
    }
}

impl LocalBootObservation {
    pub fn from_macos_read(machine_id: Uuid, boot_session_id: Uuid) -> Option<Self> {
        Self::from_local_read(machine_id, BootSession::MacOs(boot_session_id))
    }

    pub fn from_linux_read(machine_id: Uuid, boot_id: Uuid) -> Option<Self> {
        Self::from_local_read(machine_id, BootSession::Linux(boot_id))
    }

    pub fn from_windows_uptime_read(machine_id: Uuid, uptime_ms: u64) -> Option<Self> {
        Self::from_local_read(
            machine_id,
            BootSession::WindowsUptime(NonZeroU64::new(uptime_ms)?),
        )
    }

    fn from_local_read(machine_id: Uuid, boot: BootSession) -> Option<Self> {
        (!machine_id.is_nil() && boot.valid()).then_some(Self { machine_id, boot })
    }
}

/// Physical folder identities observed by the accepting local installation.
/// These are the existing host Folder keys, not caller paths. The lock
/// namespace is bound as well as the installation directory so replacing
/// local ownership evidence cannot silently prove cessation.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutinePhysicalBootBinding {
    installation: String,
    ownership: String,
    project: String,
    space: String,
}

impl fmt::Debug for RoutinePhysicalBootBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutinePhysicalBootBinding")
            .finish_non_exhaustive()
    }
}

impl RoutinePhysicalBootBinding {
    pub fn new(
        installation: String,
        ownership: String,
        project: String,
        space: String,
    ) -> Option<Self> {
        let binding = Self {
            installation,
            ownership,
            project,
            space,
        };
        binding.valid().then_some(binding)
    }

    /// Validate persisted physical evidence against the current installation
    /// namespace without assuming the historic project or Space still
    /// resolves. This does not prove any old execution or its cessation.
    pub fn matches_installation(&self, installation: &str, ownership: &str) -> bool {
        self.valid() && self.installation == installation && self.ownership == ownership
    }

    /// Compare a previously validated installation marker with the existing
    /// physical project claim, regardless of its current registration ID.
    pub fn matches_project_key(&self, project: &str) -> bool {
        self.valid() && self.project == project
    }

    /// Compare the original physical Space independently of its old parent.
    /// A renamed or formerly registered child must not lose a prior fence.
    pub fn matches_space_key(&self, space: &str) -> bool {
        self.valid() && self.space == space
    }

    pub(super) fn valid(&self) -> bool {
        // Folder::lock_name supplies p-<device>-<file id>. Bound both
        // components, reject noncanonical numbers and the empty identity.
        [
            &self.installation,
            &self.ownership,
            &self.project,
            &self.space,
        ]
        .into_iter()
        .all(|key| {
            key.strip_prefix("p-")
                .and_then(|key| key.split_once('-'))
                .is_some_and(|(device, file)| {
                    [device, file].into_iter().all(|part| {
                        !part.is_empty()
                            && part.len() <= 32
                            && (part.len() == 1 || !part.starts_with('0'))
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    }) && file != "0"
                })
        })
    }
}

/// Immutable operational admission metadata, prepared before spawn/prompt.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "StoredBootWitness", into = "StoredBootWitness")]
pub struct RoutineBootWitness {
    scope: RoutineBootScope,
    boot: BootSession,
    physical_binding: Option<RoutinePhysicalBootBinding>,
}

// Preserve the existing macOS object byte shape. Exactly one platform field
// must be present. Untagged strict variants reject mixed/unknown/missing
// fields rather than silently treating them as a legacy absent observation.
#[derive(Serialize, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum StoredBootWitness {
    MacOs {
        scope: RoutineBootScope,
        macos_boot_session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        physical_binding: Option<RoutinePhysicalBootBinding>,
    },
    Linux {
        scope: RoutineBootScope,
        linux_boot_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        physical_binding: Option<RoutinePhysicalBootBinding>,
    },
    Windows {
        scope: RoutineBootScope,
        windows_uptime_ms: NonZeroU64,
        physical_binding: RoutinePhysicalBootBinding,
    },
}

impl From<StoredBootWitness> for RoutineBootWitness {
    fn from(stored: StoredBootWitness) -> Self {
        match stored {
            StoredBootWitness::MacOs {
                scope,
                macos_boot_session_id,
                physical_binding,
            } => Self {
                scope,
                boot: BootSession::MacOs(macos_boot_session_id),
                physical_binding,
            },
            StoredBootWitness::Linux {
                scope,
                linux_boot_id,
                physical_binding,
            } => Self {
                scope,
                boot: BootSession::Linux(linux_boot_id),
                physical_binding,
            },
            StoredBootWitness::Windows {
                scope,
                windows_uptime_ms,
                physical_binding,
            } => Self {
                scope,
                boot: BootSession::WindowsUptime(windows_uptime_ms),
                physical_binding: Some(physical_binding),
            },
        }
    }
}

impl From<RoutineBootWitness> for StoredBootWitness {
    fn from(witness: RoutineBootWitness) -> Self {
        let RoutineBootWitness {
            scope,
            boot,
            physical_binding,
        } = witness;
        match boot {
            BootSession::MacOs(macos_boot_session_id) => Self::MacOs {
                scope,
                macos_boot_session_id,
                physical_binding,
            },
            BootSession::Linux(linux_boot_id) => Self::Linux {
                scope,
                linux_boot_id,
                physical_binding,
            },
            BootSession::WindowsUptime(windows_uptime_ms) => Self::Windows {
                scope,
                windows_uptime_ms,
                // Windows has no historic unbound witness format.
                physical_binding: physical_binding.expect("Windows witnesses are bound"),
            },
        }
    }
}

impl fmt::Debug for RoutineBootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutineBootWitness")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl RoutineBootWitness {
    pub fn new(scope: RoutineBootScope, boot: LocalBootObservation) -> Option<Self> {
        if matches!(boot.boot, BootSession::WindowsUptime(_)) {
            return None;
        }
        (scope.valid() && scope.runtime.machine_id == boot.machine_id).then_some(Self {
            scope,
            boot: boot.boot,
            physical_binding: None,
        })
    }

    /// Prepare physical binding before accepting the ACP spawn. An existing
    /// unbound run must not be rewritten with a retrospective observation.
    pub fn new_bound(
        scope: RoutineBootScope,
        boot: LocalBootObservation,
        physical_binding: RoutinePhysicalBootBinding,
    ) -> Option<Self> {
        (scope.valid() && scope.runtime.machine_id == boot.machine_id && physical_binding.valid())
            .then_some(Self {
                scope,
                boot: boot.boot,
                physical_binding: Some(physical_binding),
            })
    }

    /// Recheck a bound native sample for the independently verified same
    /// live owner. The original witness remains immutable. This predicate
    /// grants neither cessation evidence nor authority to identify a boot
    /// after owner loss.
    pub fn matches_reobservation_for_live_owner(&self, current: &Self) -> bool {
        self.scope == current.scope
            && self.scope.valid()
            && current
                .physical_binding
                .as_ref()
                .is_some_and(|physical| self.matches_physical(physical))
            && self.boot.matches_live_reobservation(current.boot)
    }

    pub(super) fn matches_execution_scope(
        &self,
        scope: &crate::process::execution_scope::ExecutionScopeObservation,
    ) -> bool {
        use crate::process::execution_scope::ExecutionScopeKind;
        matches!(
            (&self.boot, &scope.kind),
            (BootSession::MacOs(_), ExecutionScopeKind::UnixBootOnly)
                | (
                    BootSession::Linux(_),
                    ExecutionScopeKind::UnixBootOnly | ExecutionScopeKind::LinuxSystemd(_)
                )
                | (
                    BootSession::WindowsUptime(_),
                    ExecutionScopeKind::WindowsJob
                )
        ) && self
            .physical_binding
            .as_ref()
            .is_some_and(RoutinePhysicalBootBinding::valid)
    }

    pub(super) fn matches_physical(&self, observed: &RoutinePhysicalBootBinding) -> bool {
        observed.valid() && self.physical_binding.as_ref() == Some(observed)
    }

    /// Recheck a witness already selected from the exact prior admission
    /// within the protected recovery transaction. This is a native sample
    /// comparison, not authority to select a row or release a scope.
    pub fn prior_boot_ended_by(&self, observation: LocalBootObservation) -> bool {
        self.scope.valid()
            && self
                .physical_binding
                .as_ref()
                .is_some_and(RoutinePhysicalBootBinding::valid)
            && self.scope.runtime.machine_id == observation.machine_id
            && self.boot.ended_by(observation.boot)
    }

    /// Validate the immutable prior boot before an ACP row exists. This
    /// observation is not release evidence for a bound execution scope.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn matches_prior_admission_boot(
        &self,
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
        launch_id: Option<&str>,
        physical: &RoutinePhysicalBootBinding,
        observation: LocalBootObservation,
    ) -> bool {
        self.matches(admission, routine_id, routine_run_id, launch_id)
            && self.matches_physical(physical)
            && self.scope.runtime.machine_id == observation.machine_id
            && self.boot.ended_by(observation.boot)
    }

    pub(super) fn matches(
        &self,
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
        launch_id: Option<&str>,
    ) -> bool {
        self.boot.valid()
            && (!matches!(self.boot, BootSession::WindowsUptime(_))
                || self.physical_binding.is_some()
                    && admission.execution_scope_id.is_some_and(|id| !id.is_nil()))
            && self
                .physical_binding
                .as_ref()
                .is_none_or(RoutinePhysicalBootBinding::valid)
            && self
                .scope
                .matches(admission, routine_id, routine_run_id, launch_id)
    }
}

/// Narrow evidence about the prior local process tree, bound to the exact
/// old run. No lifecycle or writer state is changed by this result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineBootCessation(RoutineBootScope);

impl RoutineBootCessation {
    pub fn scope(&self) -> &RoutineBootScope {
        &self.0
    }
}

impl RoutineRunRecord {
    /// The host must independently verify the same physical project,
    /// installation and old owner under the project lease before supplying
    /// the old scope. A changed UUID or lower Windows uptime alone cannot
    /// prove source identity, and an unavailable read supplies no evidence.
    pub fn prior_boot_cessation(
        &self,
        verified_scope: &RoutineBootScope,
        observation: Option<LocalBootObservation>,
    ) -> Option<RoutineBootCessation> {
        if self.terminal_status.is_some() {
            return None;
        }
        self.boot_cessation(verified_scope, observation)
    }

    /// The same exact prior-boot boundary, for the separate release of
    /// a terminal scope. The caller also verifies physical binding.
    pub(super) fn boot_cessation(
        &self,
        verified_scope: &RoutineBootScope,
        observation: Option<LocalBootObservation>,
    ) -> Option<RoutineBootCessation> {
        let admission = self.admission.as_ref()?;
        let witness = admission.boot_witness.as_ref()?;
        let observation = observation?;
        // Windows has only the new pre-effect contract: a reset cannot
        // recover an unbound/legacy run as if it had an exact Job scope.
        if matches!(witness.boot, BootSession::WindowsUptime(_))
            && self.execution_scope.as_ref().is_none_or(|scope| {
                !scope.valid()
                    || admission.execution_scope_id != Some(scope.id)
                    || !witness.matches_execution_scope(scope)
            })
        {
            return None;
        }
        if self.launch != RoutineRunLaunch::Acp
            || self.owner_path != admission.owner.owner_path
            || !witness.matches(
                admission,
                &self.routine_id,
                &self.routine_run_id,
                Some(&self.launch_id),
            )
            || &witness.scope != verified_scope
            || observation.machine_id != witness.scope.runtime.machine_id
            || !witness.boot.ended_by(observation.boot)
        {
            return None;
        }
        Some(RoutineBootCessation(witness.scope.clone()))
    }
}
