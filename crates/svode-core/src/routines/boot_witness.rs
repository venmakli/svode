//! Prepared local evidence for macOS and Linux Routine recovery. This is a proof of
//! cessation across a boot boundary, not authority to settle or admit work.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
    fn valid(&self) -> bool {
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

    fn matches(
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

// Keep the platform in the identity, not just in the reader. A different
// UUID from another kernel implementation is not a reboot observation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BootSession {
    MacOs(Uuid),
    Linux(Uuid),
}

impl BootSession {
    fn valid(self) -> bool {
        match self {
            Self::MacOs(id) | Self::Linux(id) => !id.is_nil(),
        }
    }

    fn ended_by(self, current: Self) -> bool {
        if !self.valid() || !current.valid() {
            return false;
        }
        match (self, current) {
            (Self::MacOs(previous), Self::MacOs(now))
            | (Self::Linux(previous), Self::Linux(now)) => previous != now,
            _ => false,
        }
    }
}

/// A current observation, not deserializable or part of a request. Only the
/// accepting local host supplies this from its read-only kernel UUID.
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

    fn from_local_read(machine_id: Uuid, boot: BootSession) -> Option<Self> {
        (!machine_id.is_nil() && boot.valid()).then_some(Self { machine_id, boot })
    }
}

/// Immutable operational admission metadata, prepared before spawn/prompt.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "StoredBootWitness", into = "StoredBootWitness")]
pub struct RoutineBootWitness {
    scope: RoutineBootScope,
    boot: BootSession,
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
    },
    Linux {
        scope: RoutineBootScope,
        linux_boot_id: Uuid,
    },
}

impl From<StoredBootWitness> for RoutineBootWitness {
    fn from(stored: StoredBootWitness) -> Self {
        match stored {
            StoredBootWitness::MacOs {
                scope,
                macos_boot_session_id,
            } => Self {
                scope,
                boot: BootSession::MacOs(macos_boot_session_id),
            },
            StoredBootWitness::Linux {
                scope,
                linux_boot_id,
            } => Self {
                scope,
                boot: BootSession::Linux(linux_boot_id),
            },
        }
    }
}

impl From<RoutineBootWitness> for StoredBootWitness {
    fn from(witness: RoutineBootWitness) -> Self {
        let RoutineBootWitness { scope, boot } = witness;
        match boot {
            BootSession::MacOs(macos_boot_session_id) => Self::MacOs {
                scope,
                macos_boot_session_id,
            },
            BootSession::Linux(linux_boot_id) => Self::Linux {
                scope,
                linux_boot_id,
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
        (scope.valid() && scope.runtime.machine_id == boot.machine_id).then_some(Self {
            scope,
            boot: boot.boot,
        })
    }

    pub(super) fn matches(
        &self,
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
        launch_id: Option<&str>,
    ) -> bool {
        self.boot.valid()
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
    /// the old scope. A different kernel boot UUID alone cannot prove
    /// identity, and neither an unavailable read nor a snapshot is evidence.
    pub fn prior_boot_cessation(
        &self,
        verified_scope: &RoutineBootScope,
        observation: Option<LocalBootObservation>,
    ) -> Option<RoutineBootCessation> {
        let admission = self.admission.as_ref()?;
        let witness = admission.boot_witness.as_ref()?;
        let observation = observation?;
        if self.terminal_status.is_some()
            || self.launch != RoutineRunLaunch::Acp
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
