//! Live evidence tied to the exact original turn and registered source.
use crate::{
    identity::{ProjectAddressError, RuntimeHost},
    lifecycle::RoutineProducerGeneration,
    local::{LocalError, LocalOwner, ProjectLease},
};
use svode_agents::{AgentRuntime, AgentRuntimeError, SessionTurnWitness, identity::SessionKey};
use svode_core::routines::model::{RoutineExecutionOwner, RoutineOwnerDescriptor};
use svode_core::{
    git::access::RepositoryAccessReason,
    routines::{
        RoutineStoreError, automatic_admission::PrepareRemoteResult, model::ResolvedRoutineOwner,
        service::RoutineServiceError,
    },
};

use std::fmt;
/// The immutable source of one admitted ACP run. These identifiers bind the
/// witness to its record; they are not proof of a physical folder or lease.
#[derive(Debug, Clone, PartialEq, Eq)]

pub struct RoutineAttemptIdentity {
    pub project_id: String,
    pub owner: RoutineOwnerDescriptor,
    pub runtime: RoutineExecutionOwner,
    pub routine_id: String,
    pub routine_run_id: String,
    pub launch_id: String,
}

/// Physical folder identities observed by the accepting local installation.
#[derive(Clone, PartialEq, Eq)]

pub(crate) struct RoutinePhysicalSource {
    installation: String,
    ownership: String,
    project: String,
    space: String,
}

impl fmt::Debug for RoutinePhysicalSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutinePhysicalSource")
            .finish_non_exhaustive()
    }
}

impl RoutinePhysicalSource {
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

    pub fn matches_project_key(&self, project: &str) -> bool {
        self.valid() && self.project == project
    }

    fn valid(&self) -> bool {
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

#[derive(Debug)]
pub enum PreparedRemoteRefusal {
    Prepare(PrepareRemoteResult),
    ResolvedLoss,
    Unresolved(RepositoryAccessReason),
}

#[derive(Debug, thiserror::Error)]
pub enum RoutineAttemptError {
    #[error(transparent)]
    Ownership(#[from] LocalError),
    #[error(transparent)]
    Address(#[from] ProjectAddressError),
    #[error(transparent)]
    Routine(#[from] RoutineServiceError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error(transparent)]
    Agent(#[from] AgentRuntimeError),
    #[error("The registered Routine source or runtime owner does not match")]
    WrongScope,
    #[error("The admitted Routine execution has no available one-shot turn")]
    TurnUnavailable,
}

#[derive(Clone)]
pub struct RoutinePromptProducer {
    agents: AgentRuntime,
    scope: RoutineAttemptIdentity,
    scope_id: uuid::Uuid,
    work_id: u64,
    generation: RoutineProducerGeneration,
    turn: SessionTurnWitness,
}

impl RoutinePromptProducer {
    pub(crate) fn original(
        agents: AgentRuntime,
        scope: RoutineAttemptIdentity,
        scope_id: uuid::Uuid,
        work_id: u64,
        generation: RoutineProducerGeneration,
        turn: SessionTurnWitness,
    ) -> Self {
        Self {
            agents,
            scope,
            scope_id,
            work_id,
            generation,
            turn,
        }
    }

    pub(crate) fn evidence(&self) -> svode_core::routines::lifecycle::ExecutionEvidence {
        use svode_agents::status::SessionState;
        use svode_core::routines::{lifecycle::ExecutionEvidence, model::RoutineRunLiveState};
        match self.agents.current_turn_state(&self.turn) {
            Some(SessionState::Running) => {
                ExecutionEvidence::OriginalTurn(RoutineRunLiveState::Running)
            }
            Some(SessionState::RequiresAction { .. }) => {
                ExecutionEvidence::OriginalTurn(RoutineRunLiveState::RequiresAction)
            }
            _ => ExecutionEvidence::Finalizing,
        }
    }

    pub(crate) fn interrupt_for_shutdown(&self) {
        self.agents.interrupt_for_shutdown(&self.turn);
    }

    pub(crate) fn cancel_original(&self) -> bool {
        self.agents.cancel_current_turn(&self.turn)
    }

    pub fn scope(&self) -> &RoutineAttemptIdentity {
        &self.scope
    }

    pub fn scope_id(&self) -> uuid::Uuid {
        self.scope_id
    }

    pub fn work_id(&self) -> u64 {
        self.work_id
    }

    pub fn session(&self) -> &SessionKey {
        self.turn.session()
    }

    pub fn turn_id(&self) -> &str {
        self.turn.turn_id()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_managed_token(&self, runtime: &AgentRuntime, token: &str) -> bool {
        runtime.is_current_managed_token(&self.turn, token)
    }

    pub(crate) fn matches_generation(&self, generation: &RoutineProducerGeneration) -> bool {
        self.generation.matches(generation)
    }

    // The protected one-use generation admits a single actual turn. All
    // publication fields are private and immutable across weak clones.
    pub(crate) fn same_publication(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.scope_id == other.scope_id
            && self.work_id == other.work_id
            && self.generation.matches(&other.generation)
            && self.session() == other.session()
            && self.turn_id() == other.turn_id()
    }
}

pub(crate) fn resolve_registered_routine_source(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_id: &str,
    machine_id: uuid::Uuid,
    descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
) -> Result<(ResolvedRoutineOwner, RoutinePhysicalSource), RoutineAttemptError> {
    use crate::identity::ProjectAddress;
    use svode_core::routines::{
        model::{RoutineOwnerInputKind, RoutineOwnerKind},
        service::resolve_owner,
    };
    let address = ProjectAddress {
        machine_id,
        project_id: project_id.to_owned(),
    };
    let space_id = &descriptor.space_id;
    let space = host.resolve_space(&address, (space_id != "root").then_some(space_id.as_str()))?;
    // Resolve the registered Space itself to get the existing
    // operational store key. The immutable historic collection owner
    // belongs to the run record, not today's collection/definition.
    let source = resolve_owner(
        &space.project_path,
        &space.space_path,
        space_id,
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )?;
    if descriptor.kind != RoutineOwnerKind::Collection && &source.descriptor != descriptor {
        return Err(RoutineAttemptError::WrongScope);
    }
    let [installation, ownership, project, space] =
        owner.physical_project_keys(host, lease, &source.project_path, &source.space_path)?;
    let binding = RoutinePhysicalSource::new(installation, ownership, project, space)
        .ok_or(RoutineAttemptError::WrongScope)?;
    Ok((source, binding))
}
