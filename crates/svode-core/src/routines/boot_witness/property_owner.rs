//! Immutable identity of one accepted in-process property action owner.
//! This is not a process scope, cessation proof or recovery permit.

use super::{BootSession, LocalBootObservation, RoutinePhysicalBootBinding};
use crate::routines::model::{
    RoutineActionType, RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger,
    RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission, RoutineRunInitiator,
};
use crate::runtime::identity::CallerIdentity;
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PropertyOwnerBootWitness {
    intent_id: Uuid,
    project_id: String,
    owner: RoutineOwnerDescriptor,
    runtime: RoutineExecutionOwner,
    routine_id: String,
    routine_run_id: String,
    action: RoutineActionType,
    account: CallerIdentity,
    physical: RoutinePhysicalBootBinding,
    boot: BootSession,
}

impl fmt::Debug for PropertyOwnerBootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertyOwnerBootWitness")
            .field("routine_id", &self.routine_id)
            .field("routine_run_id", &self.routine_run_id)
            .field("intent_id", &self.intent_id)
            .finish_non_exhaustive()
    }
}

impl PropertyOwnerBootWitness {
    /// Initial host preparation only. A stored witness cannot be rebound
    /// to a later observation or another original action/intent.
    pub fn new(
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
        intent_id: Uuid,
        account: CallerIdentity,
        physical: RoutinePhysicalBootBinding,
        observation: LocalBootObservation,
    ) -> Option<Self> {
        if admission.property_owner_boot_witness.is_some()
            || observation.machine_id != admission.runtime.machine_id
        {
            return None;
        }
        let witness = Self {
            intent_id,
            project_id: admission.project_id.clone(),
            owner: admission.owner.clone(),
            runtime: admission.runtime,
            routine_id: routine_id.to_owned(),
            routine_run_id: routine_run_id.to_owned(),
            action: RoutineActionType::UpdateProperties,
            account,
            physical,
            boot: observation.boot,
        };
        witness
            .matches_admission(admission, routine_id, routine_run_id)
            .then_some(witness)
    }

    fn valid(&self) -> bool {
        !self.intent_id.is_nil()
            && !self.project_id.is_empty()
            && self.owner.kind == RoutineOwnerKind::Collection
            && !self.owner.owner_path.is_empty()
            && self.owner.owner_path != "."
            && !self.owner.space_id.is_empty()
            && !self.runtime.machine_id.is_nil()
            && !self.runtime.instance_id.is_nil()
            && !self.routine_id.is_empty()
            && !self.routine_run_id.is_empty()
            && self.action == RoutineActionType::UpdateProperties
            && !self.account.participant_id.is_nil()
            && !self.account.device_id.is_nil()
            && self.physical.valid()
            && self.boot.valid()
    }

    pub fn matches_intent(&self, intent_id: Uuid) -> bool {
        self.valid() && self.intent_id == intent_id
    }

    pub(in crate::routines) fn matches_admission(
        &self,
        admission: &RoutineRunAdmission,
        routine_id: &str,
        routine_run_id: &str,
    ) -> bool {
        self.valid()
            && admission.project_id == self.project_id
            && admission.owner == self.owner
            && admission.runtime == self.runtime
            && routine_id == self.routine_id
            && routine_run_id == self.routine_run_id
            && admission.executor == RoutineExecutionAgent::Runtime
            && admission.boot_witness.is_none()
            && admission.execution_scope_id.is_none()
            && matches!(admission.trigger, RoutineExecutionTrigger::Event { .. })
            && matches!(admission.initiator, RoutineRunInitiator::Automatic { participant_id } if participant_id == self.account.participant_id)
    }

    /// Validate immutable marker evidence without requiring a current boot.
    /// A successfully decoded historic binding is not recovery authority.
    pub fn matches_marker(
        &self,
        intent_id: Uuid,
        project_id: &str,
        owner: &RoutineOwnerDescriptor,
        runtime: RoutineExecutionOwner,
        routine_id: &str,
        routine_run_id: &str,
        action: RoutineActionType,
        account: CallerIdentity,
        physical: &RoutinePhysicalBootBinding,
    ) -> bool {
        self.account == account
            && self.matches_discovery_identity(
                intent_id,
                project_id,
                owner,
                runtime,
                routine_id,
                routine_run_id,
                action,
                physical,
            )
    }

    /// Immutable marker comparison without authorizing the current
    /// account or a later boot. The actual namespace owner checks those
    /// separately before supplying retained evidence.
    pub(in crate::routines) fn matches_discovery_identity(
        &self,
        intent_id: Uuid,
        project_id: &str,
        owner: &RoutineOwnerDescriptor,
        runtime: RoutineExecutionOwner,
        routine_id: &str,
        routine_run_id: &str,
        action: RoutineActionType,
        physical: &RoutinePhysicalBootBinding,
    ) -> bool {
        self.matches_intent(intent_id)
            && self.project_id == project_id
            && &self.owner == owner
            && self.runtime == runtime
            && self.routine_id == routine_id
            && self.routine_run_id == routine_run_id
            && self.action == action
            && &self.physical == physical
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(in crate::routines) fn matches_physical(
        &self,
        physical: &RoutinePhysicalBootBinding,
    ) -> bool {
        self.valid() && &self.physical == physical
    }

    /// Check the source/platform of a prior in-process property owner.
    /// The startup host independently proves the exact old instance lock
    /// is released under the same namespace transaction. Boot generation
    /// need not change because this action has no child execution scope.
    /// This predicate is neither ACP cessation nor action permission.
    #[cfg(any(test, target_os = "macos", target_os = "linux"))]
    pub(in crate::routines) fn matches_prior_owner(
        &self,
        physical: &RoutinePhysicalBootBinding,
        observation: LocalBootObservation,
    ) -> bool {
        self.valid()
            && &self.physical == physical
            && self.runtime.machine_id == observation.machine_id
            && observation.boot.valid()
            && matches!(
                (self.boot, observation.boot),
                (BootSession::MacOs(_), BootSession::MacOs(_))
                    | (BootSession::Linux(_), BootSession::Linux(_))
                    | (BootSession::WindowsUptime(_), BootSession::WindowsUptime(_))
            )
    }

    /// Recheck the actual independently verified live accepting owner
    /// and original physical source. Nondecreasing Windows uptime grants
    /// neither cessation nor proof of boot identity after owner loss.
    pub fn matches_current(
        &self,
        runtime: RoutineExecutionOwner,
        account: CallerIdentity,
        physical: &RoutinePhysicalBootBinding,
        observation: LocalBootObservation,
    ) -> bool {
        self.valid()
            && self.runtime == runtime
            && self.account == account
            && &self.physical == physical
            && self.runtime.machine_id == observation.machine_id
            && self.boot.matches_live_reobservation(observation.boot)
    }
}
