//! Current Routine selection from the same elected server, live startup
//! gate, physical claim, repository lock and verified cache. A neutral
//! observation grants no admission; the manual owner uses the same locked
//! selection and existing marked writer.

use super::*;
use crate::{
    Connection, RuntimeError,
    channel::OperationKey,
    error::AppError,
    lifecycle::{CurrentManualOperation, Work, WorkLease},
    routine_execution::{
        boot_witness::{
            PreparedLocalRoutineExecution, PreparedManualAdmissionResult,
            PreparedRoutineAdmissionError, StartedLocalRoutineExecution,
        },
        dispatch_preflight::{
            Readiness, ReadyExecutor, executor_readiness, property_dispatch_paths,
            resolve_current_executor, setting_values,
        },
    },
    routines::host::{RoutineMutationRuntime, authorize_mutation_snapshot, mutation_repository},
};
use svode_agents::{
    LaunchRefused, LaunchValues,
    host::{AgentSetupHost, sessions::AgentSessionHost},
    registry::{AdapterRuntimeRegistry, ManualRoutineLaunchInput},
};
use svode_core::{
    agent_actors::executor::ExecutorResolution,
    git::{
        access::{
            ACCESS_STORE_FILE, RepositoryAccessSnapshot, ensure_mutation_paths_were_authorized,
            resolve_repository,
        },
        state::GitRuntime,
        version_context::VersionWork,
    },
    routines::{
        authority,
        automatic_admission::{AutomaticAdmission, AutomaticCoordination},
        boot_witness::RoutineBootScope,
        dispatch::{
            RoutineDispatchCandidate, RoutineDispatchRequest, RoutineDispatchSelection,
            select_dispatch_candidate,
        },
        model::{
            ResolvedRoutineOwner, RoutineAction, RoutineCatalogSnapshot, RoutineDefinition,
            RoutineDispatchBlockedCode, RoutineExecutionAgent, RoutineExecutionOwner,
            RoutineExecutionTrigger, RoutineLaunchRefusal, RoutineOwnerInputKind,
            RoutineRunAdmission, RoutineRunInitiator, RoutineRunRecord, RoutineTrigger,
        },
        observation::CollectionEventPayload,
        operational::{
            NewAdmittedRoutineRun, QueuedRoutineEvent, RoutineAdmissionBlocker,
            RoutineRunAdmitResult,
            clearance_pending::{RoutineClearanceBlocker, RoutineClearanceSource},
        },
        service,
    },
};

/// For a concrete queued event the caller supplies its observed event, not
/// an invented fingerprint or a claim/permission for that event.
pub enum CurrentRoutineDispatchRequest<'a> {
    Manual {
        routine_id: &'a str,
        expected_fingerprint: Option<&'a str>,
    },
    Scheduled {
        routine_id: &'a str,
    },
    Event(&'a QueuedRoutineEvent),
}

impl CurrentRoutineDispatchRequest<'_> {
    fn selection(&self) -> RoutineDispatchRequest<'_> {
        match self {
            Self::Manual {
                routine_id,
                expected_fingerprint,
            } => RoutineDispatchRequest::Manual {
                routine_id,
                expected_fingerprint: *expected_fingerprint,
            },
            Self::Scheduled { routine_id } => RoutineDispatchRequest::Scheduled { routine_id },
            Self::Event(event) => RoutineDispatchRequest::Event {
                routine_id: &event.routine_id,
                definition_fingerprint: &event.definition_fingerprint,
            },
        }
    }
}

/// An identifier to observe in the current automatic source. Neither the
/// event payload nor the schedule transition is supplied by the caller.
pub enum CurrentAutomaticRoutineRequest<'a> {
    Scheduled { routine_id: &'a str },
    Event { queue_key: &'a str },
}

enum CurrentSelectionRequest<'a> {
    Neutral(CurrentRoutineDispatchRequest<'a>),
    Automatic(CurrentAutomaticRoutineRequest<'a>),
}

/// The actual neutral intent; no Work, row, journal, marker or action
/// permit has been established. Later automatic dispatch must consume the
/// original private locked selection, not a plan constructed by a caller.
pub enum PreparedCurrentAutomaticDispatch {
    NotReady(CurrentRoutineDispatch),
    Intent(Box<PreparedCurrentAutomaticIntent>),
}

pub struct PreparedCurrentAutomaticIntent {
    ready: Box<CurrentRoutineReady>,
    automatic: CurrentAutomaticIntent,
}

impl PreparedCurrentAutomaticIntent {
    pub fn ready(&self) -> &CurrentRoutineReady {
        &self.ready
    }

    pub fn admission_intent(&self) -> &AutomaticAdmission {
        &self.automatic.admission
    }

    pub fn event(&self) -> Option<&QueuedRoutineEvent> {
        self.automatic.event.as_ref()
    }
}

/// Bound to the original selection under its project/repository guards.
/// The verified neutral read hold is released before a later marked owner.
struct CurrentAutomaticIntent {
    admission: AutomaticAdmission,
    event: Option<QueuedRoutineEvent>,
}

pub enum CurrentRoutineDispatch {
    /// A neutral observation, not a successful dispatch or admission token.
    Ready(Box<CurrentRoutineReady>),
    AlreadyRunning(Box<RoutineRunRecord>),
    Fenced(CurrentRoutineFence),
    Blocked {
        code: RoutineDispatchBlockedCode,
        message: String,
        current_fingerprint: Option<String>,
        refusal: Option<RoutineLaunchRefusal>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum CurrentRoutineFence {
    /// The ordinary outcome is already committed; its execution fence is not.
    RetainedExecution(Box<RoutineRunRecord>),
    /// The exact row was released/settled, but its marker or Work remains.
    ClearancePending(Box<RoutineRunRecord>),
    /// The remote claim may already have committed; no replay is authorized.
    PendingAutomaticIntent,
    /// Neither an actual current Work nor a verified cessation observation.
    Unknown,
}

pub struct CurrentRoutineReady {
    pub address: ProjectAddress,
    source: CurrentSource,
    database: DatabaseIncarnation,
    pub candidate: RoutineDispatchCandidate,
    pub fingerprint: String,
    pub repository: PathBuf,
    pub access: RepositoryAccessSnapshot,
    pub action: CurrentRoutineAction,
}

impl CurrentRoutineReady {
    /// The exact original source observed under the repository lock,
    /// retaining the original claim/binding without exposing them as a
    /// caller's authority. Later admission still must reobserve it.
    pub fn owner(&self) -> &ResolvedRoutineOwner {
        &self.source.owner
    }

    pub fn database_incarnation(&self) -> DatabaseIncarnation {
        self.database
    }
}

/// Private locked selection. The public neutral caller drops both guards,
/// whereas prepared manual dispatch consumes the exact selected source under
/// these original guards, with no neutral store read lock retained.
struct LockedCurrentRoutineReady {
    ready: Box<CurrentRoutineReady>,
    catalog: RoutineCatalogSnapshot,
    automatic: Option<CurrentAutomaticIntent>,
    project: tokio::sync::OwnedMutexGuard<()>,
    repository: tokio::sync::OwnedMutexGuard<()>,
}

enum LockedCurrentRoutineDispatch {
    Ready(Box<LockedCurrentRoutineReady>),
    NotReady(CurrentRoutineDispatch),
}

/// The accepting host has not yet accepted the first prompt. Only a
/// positive marked admission and a real scoped ACP start yield a handoff.
/// Neither a terminal outcome nor a public launched result is implied.
pub enum PreparedCurrentManualDispatch {
    NotReady(CurrentRoutineDispatch),
    Refused {
        refusal: CurrentManualAdmissionRefusal,
        never_started_cleared: bool,
    },
    StartUnconfirmed {
        record: Box<RoutineRunRecord>,
        refusal: LaunchRefused,
    },
    ScopePrepared(Box<PreparedCurrentManualExecution>),
}

pub enum CurrentManualAdmissionRefusal {
    Ordinary(Box<RoutineRunAdmitResult>),
    ClearancePending(Box<RoutineRunRecord>),
}

/// Original one-shot scoped execution, with the original accepted Work and
/// claim (not a second admission). The next slice must consume this actual
/// handoff for the Git Work, prompt and settlement task.
pub struct PreparedCurrentManualExecution {
    execution: StartedLocalRoutineExecution,
    record: RoutineRunRecord,
    prompt: String,
    definition: RoutineDefinition,
    owner: ResolvedRoutineOwner,
    repository: PathBuf,
    access: RepositoryAccessSnapshot,
    #[expect(
        dead_code,
        reason = "original claim retained for the next prompt/settlement slice"
    )]
    claim: ProjectLease,
    #[expect(
        dead_code,
        reason = "original Work retained for the next prompt/settlement slice"
    )]
    work: WorkLease,
}

impl PreparedCurrentManualExecution {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn definition(&self) -> &RoutineDefinition {
        &self.definition
    }

    pub fn session(&self) -> &svode_agents::identity::SessionKey {
        self.execution.session()
    }

    pub fn work_id(&self) -> u64 {
        self.execution.original_work_id()
    }

    pub fn owner(&self) -> &ResolvedRoutineOwner {
        &self.owner
    }

    pub fn repository(&self) -> &Path {
        &self.repository
    }

    pub fn access_snapshot(&self) -> &RepositoryAccessSnapshot {
        &self.access
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CurrentManualDispatchError {
    #[error("Manual Routine caller is not the current accepted local Interface")]
    CallerUnavailable,
    #[error("Manual Routine operation key belongs to another instance or is empty")]
    InvalidOperationKey,
    #[error(transparent)]
    Preflight(#[from] CurrentRoutinePreflightError),
    #[error("Manual Routine Work refused: {0:?}")]
    Work(RuntimeError),
    #[error(transparent)]
    Preparation(#[from] RoutineBootRecoveryError),
    /// A failure here is not evidence of a no-effect admission. The
    /// existing marked owner retains any protection already established.
    #[error(transparent)]
    Admission(#[from] PreparedRoutineAdmissionError),
}

pub enum CurrentRoutineAction {
    RunAgent(Box<ReadyExecutor>),
    UpdateProperties { mutation_paths: Vec<PathBuf> },
}

/// Refusal to observe the exact current source (including unopened or
/// unverified stores). The existing startup admission code stays intact.
#[derive(Debug, thiserror::Error)]
pub enum CurrentRoutinePreflightError {
    #[error("Current registered Routine source or selection changed or is unavailable")]
    SourceUnavailable,
    #[error("Current Routine admission is fenced: {0:?}")]
    Admission(RuntimeError),
    #[error(transparent)]
    Source(#[from] RoutineBootRecoveryError),
    #[error(transparent)]
    Owner(#[from] AppError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
}

impl CurrentRoutineDispatch {
    fn blocked(code: RoutineDispatchBlockedCode, message: impl Into<String>) -> Self {
        Self::Blocked {
            code,
            message: message.into(),
            current_fingerprint: None,
            refusal: None,
        }
    }
}

/// Original retained claim and actual current source, never acquired as a
/// consequence of dispatch. The core resolver of registered sources is
/// also the recovery/marked execution resolver.
struct CurrentSource {
    owner: ResolvedRoutineOwner,
    binding: RoutinePhysicalBootBinding,
    owner_physical: String,
    lease: ProjectLease,
}

impl CurrentSource {
    fn matches(&self, other: &Self) -> bool {
        self.owner.descriptor == other.owner.descriptor
            && self.owner.index_key == other.owner.index_key
            && self.owner.project_path == other.owner.project_path
            && self.owner.space_path == other.owner.space_path
            && self.owner.owner_root == other.owner.owner_root
            && self.binding == other.binding
            && self.owner_physical == other.owner_physical
            && self
                .lease
                .matches_generation(&other.lease.observe_generation())
    }
}

impl StartupGate {
    fn current_source(
        self: &Arc<Self>,
        lifecycle: &Lifecycle,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        held: Option<&HeldRoutineDiscovery<'_>>,
    ) -> Result<CurrentSource, CurrentRoutinePreflightError> {
        lifecycle
            .check_current_routine_admission(self, address, held)
            .map_err(CurrentRoutinePreflightError::Admission)?;
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let lease = {
            let inventory = self.inventory.lock().unwrap();
            let clean = inventory.clean.get(address).ok_or_else(denied)?;
            self.recovery_claim(&clean.target.registration)
                .ok_or_else(denied)?
        };
        let (source, binding) = resolve_registered_routine_source(
            &self.host,
            &self.owner,
            &lease,
            &address.project_id,
            address.machine_id,
            descriptor,
        )?;
        let owner = if descriptor.kind == RoutineOwnerKind::Collection {
            service::resolve_owner(
                &source.project_path,
                &source.space_path,
                &descriptor.space_id,
                &descriptor.owner_path,
                RoutineOwnerInputKind::CollectionDirectory,
            )
            .map_err(AppError::from)?
        } else {
            source
        };
        if &owner.descriptor != descriptor {
            return Err(denied());
        }
        let owner_physical =
            LocalOwner::physical_directory_key(&owner.owner_root).map_err(|_| denied())?;
        lifecycle
            .check_current_routine_admission(self, address, held)
            .map_err(CurrentRoutinePreflightError::Admission)?;
        Ok(CurrentSource {
            owner,
            binding,
            owner_physical,
            lease,
        })
    }
}

impl ProjectRuntime {
    /// Inspect an actual protected placement's existing source without
    /// opening a Project/index/store, accepting Work or acquiring a claim.
    /// Current dispatch will later have to bind its original Work and
    /// revalidate the exact source before any marked admission.
    pub async fn preflight_current_routine(
        &self,
        lifecycle: &Lifecycle,
        git: &GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        request: CurrentRoutineDispatchRequest<'_>,
    ) -> Result<CurrentRoutineDispatch, CurrentRoutinePreflightError> {
        match Box::pin(self.select_current_routine(
            lifecycle,
            git,
            access,
            setup,
            address,
            descriptor,
            CurrentSelectionRequest::Neutral(request),
        ))
        .await?
        {
            LockedCurrentRoutineDispatch::Ready(locked) => {
                Ok(CurrentRoutineDispatch::Ready(locked.ready))
            }
            LockedCurrentRoutineDispatch::NotReady(result) => Ok(result),
        }
    }

    /// Observe a real automatic intent without taking Work or activating
    /// coordination. Only the private shared locked selector is a handoff
    /// for the subsequent automatic admission owners.
    pub async fn prepare_current_automatic_intent(
        &self,
        lifecycle: &Lifecycle,
        git: &GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        request: CurrentAutomaticRoutineRequest<'_>,
    ) -> Result<PreparedCurrentAutomaticDispatch, CurrentRoutinePreflightError> {
        match Box::pin(self.select_current_routine(
            lifecycle,
            git,
            access,
            setup,
            address,
            descriptor,
            CurrentSelectionRequest::Automatic(request),
        ))
        .await?
        {
            LockedCurrentRoutineDispatch::Ready(locked) => {
                let automatic = locked
                    .automatic
                    .ok_or(CurrentRoutinePreflightError::SourceUnavailable)?;
                Ok(PreparedCurrentAutomaticDispatch::Intent(Box::new(
                    PreparedCurrentAutomaticIntent {
                        ready: locked.ready,
                        automatic,
                    },
                )))
            }
            LockedCurrentRoutineDispatch::NotReady(result) => {
                Ok(PreparedCurrentAutomaticDispatch::NotReady(result))
            }
        }
    }

    /// Prepared in-process manual dispatch at the elected server. This is
    /// not an operation-registry entry. Only the native accepted local
    /// Interface can initiate this slice; future OwnerDevice delivery must
    /// independently authorize its caller and pass that exact identity.
    pub async fn prepare_current_manual_dispatch(
        &self,
        lifecycle: &Lifecycle,
        git: &GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        agents: &AgentSessionHost,
        caller: &Connection,
        operation: OperationKey,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: Option<&str>,
    ) -> Result<PreparedCurrentManualDispatch, CurrentManualDispatchError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let current_caller = || caller.is_current_local_interface(&gate.host);
        if !current_caller() {
            return Err(CurrentManualDispatchError::CallerUnavailable);
        }
        if operation.instance_id != gate.host.identity().instance_id || operation.key.is_nil() {
            return Err(CurrentManualDispatchError::InvalidOperationKey);
        }

        let locked = Box::pin(self.select_current_routine(
            lifecycle,
            git,
            access,
            setup,
            address,
            descriptor,
            CurrentSelectionRequest::Neutral(CurrentRoutineDispatchRequest::Manual {
                routine_id,
                expected_fingerprint,
            }),
        ))
        .await?;
        if !current_caller() {
            return Err(CurrentManualDispatchError::CallerUnavailable);
        }
        let locked = match locked {
            LockedCurrentRoutineDispatch::Ready(locked) => locked,
            LockedCurrentRoutineDispatch::NotReady(result) => {
                return Ok(PreparedCurrentManualDispatch::NotReady(result));
            }
        };
        let LockedCurrentRoutineReady {
            ready,
            catalog,
            automatic: _,
            project: project_guard,
            repository: repo_guard,
        } = *locked;
        let CurrentRoutineReady {
            address,
            source,
            database,
            candidate,
            repository,
            access: selected_access,
            action,
            ..
        } = *ready;
        let CurrentRoutineAction::RunAgent(selected) = action else {
            return Err(denied().into());
        };

        // The neutral read lock has been released, but the original project
        // and repository guards still serialize this selection/admission.
        // Re-observe the exact readiness/launch plan, not a replacement
        // winner from a second resolver or a plan accepted by a caller.
        if !source.matches(&gate.current_source(lifecycle, &address, descriptor, None)?) {
            return Err(denied().into());
        }
        let Readiness::Ready(mut current_ready) = executor_readiness(
            setup,
            &source.owner,
            candidate.executor.as_deref(),
            Default::default(),
        )
        .await
        else {
            return Err(denied().into());
        };
        let cwd = PathBuf::from(&current_ready.executor.launch_space_path)
            .canonicalize()
            .map_err(|_| denied())?;
        current_ready.launch.cwd.clone_from(&cwd);
        if cwd != source.owner.space_path
            || current_ready.executor != selected.executor
            || current_ready.launch != selected.launch
        {
            return Err(denied().into());
        }
        let cli = git
            .require_cli()
            .map_err(AppError::from)
            .map_err(CurrentRoutinePreflightError::from)?;
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let target = RoutineMutationRuntime::new(git, access, &access_path, false);
        service::revalidate_owner(&target, &source.owner, &repository)
            .await
            .map_err(CurrentRoutinePreflightError::from)?;
        if resolve_repository(&cli, &repository)
            .await
            .map_err(AppError::from)
            .map_err(CurrentRoutinePreflightError::from)?
            != repository
        {
            return Err(denied().into());
        }
        let current_access = VersionWork::unscoped(authorize_mutation_snapshot(
            git,
            access,
            &access_path,
            &repository,
        ))
        .await
        .map_err(CurrentRoutinePreflightError::from)?;
        if current_access != selected_access
            || !source.matches(&gate.current_source(lifecycle, &address, descriptor, None)?)
        {
            return Err(denied().into());
        }
        // The marked owner already rechecks the physical registered source,
        // claim, Work and DB while holding its native namespace/store. Only
        // re-observe the definition/Actor and caller here: do not recursively
        // acquire the startup namespace or neutral read lock in that check.
        let still_current = || {
            current_caller()
                && LocalOwner::physical_directory_key(&source.owner.owner_root)
                    .is_ok_and(|physical| physical == source.owner_physical)
                && service::matches_dispatch_catalog(&source.owner, &catalog)
                && resolve_current_executor(setup, &source.owner, candidate.executor.as_deref())
                    == ExecutorResolution::Resolved(selected.executor.clone())
                && source.owner.space_path.canonicalize().as_ref().ok() == Some(&cwd)
                && svode_core::git::access::local_repository_root(&source.owner.space_path)
                    .is_ok_and(|root| root == repository)
        };
        if !current_caller() {
            return Err(CurrentManualDispatchError::CallerUnavailable);
        }
        if !still_current() {
            return Err(denied().into());
        }
        let runtime = RoutineExecutionOwner {
            machine_id: address.machine_id,
            instance_id: gate.host.identity().instance_id,
        };
        let scope = RoutineBootScope {
            project_id: address.project_id.clone(),
            owner: source.owner.descriptor.clone(),
            runtime,
            routine_id: candidate.routine_id.clone(),
            routine_run_id: ulid::Ulid::new().to_string().to_ascii_lowercase(),
            launch_id: ulid::Ulid::new().to_string().to_ascii_lowercase(),
        };
        let admission = RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            runtime,
            executor: RoutineExecutionAgent::Agent {
                actor_id: selected.executor.actor_reference.clone(),
                agent: Some(selected.launch.agent.clone()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: caller.identity(),
            },
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };

        // This single Work is provisional until the existing scoped start
        // can bind it to the real session. No second Work/Git owner or
        // earlier neutral observation grants the execution.
        let prepared = PreparedLocalRoutineExecution::prepare(
            &gate.host,
            &gate.owner,
            &source.lease,
            scope.clone(),
        )?;
        let work = lifecycle
            .admit_current_manual_work(
                Work::AgentTurn {
                    agent: selected.launch.agent.clone(),
                    session: None,
                    cwd: cwd.clone(),
                },
                CurrentManualOperation {
                    key: operation,
                    participant: caller.identity().participant_id,
                    project: address.clone(),
                    owner: scope.owner.clone(),
                    routine_id: scope.routine_id.clone(),
                    definition_fingerprint: candidate.execution_fingerprint.clone(),
                },
            )
            .map_err(CurrentManualDispatchError::Work)?;
        let result = Box::pin(prepared.admit_current_manual(
            &gate.host,
            &gate.owner,
            &source.lease,
            self,
            lifecycle,
            &work,
            NewAdmittedRoutineRun {
                routine_run_id: &scope.routine_run_id,
                routine_id: &scope.routine_id,
                definition_fingerprint: &candidate.execution_fingerprint,
                definition: &candidate.definition,
                admission: &admission,
                operation_key: Some(operation.key),
                launch_id: Some(&scope.launch_id),
                accepted_at: chrono::Utc::now(),
            },
            database,
            &still_current,
        ))
        .await?;
        let admitted = match result {
            PreparedManualAdmissionResult::Admitted(admitted) => admitted,
            PreparedManualAdmissionResult::Refused {
                result,
                never_started_cleared,
            } => {
                return Ok(PreparedCurrentManualDispatch::Refused {
                    refusal: CurrentManualAdmissionRefusal::Ordinary(result),
                    never_started_cleared,
                });
            }
            PreparedManualAdmissionResult::ClearancePending {
                record,
                never_started_cleared,
            } => {
                return Ok(PreparedCurrentManualDispatch::Refused {
                    refusal: CurrentManualAdmissionRefusal::ClearancePending(record),
                    never_started_cleared,
                });
            }
        };

        // A committed record alone is not a launched session. Transfer the
        // actual original admitted attempt directly to its existing one-
        // use scoped owner, with neither selection guard held during ACP.
        let record = admitted.record().clone();
        drop(repo_guard);
        drop(project_guard);
        let values = LaunchValues {
            portable: setting_values(&selected.executor.portable_settings),
            device: setting_values(&selected.executor.device_settings),
        };
        let prompt = AdapterRuntimeRegistry.acp_routine_prompt(&ManualRoutineLaunchInput {
            instruction: candidate.definition.body.clone(),
            launch_id: scope.launch_id,
            owner_kind: match source.owner.descriptor.kind {
                RoutineOwnerKind::Project => "project",
                RoutineOwnerKind::Space => "space",
                RoutineOwnerKind::Collection => "collection",
            }
            .into(),
            owner_path: source.owner.descriptor.owner_path.clone(),
            event_context: None,
        });
        match Box::pin(admitted.start(
            &gate.host,
            &gate.owner,
            &source.lease,
            self,
            lifecycle,
            &work,
            agents,
            selected.launch,
            &values,
        ))
        .await
        {
            Ok(execution) => Ok(PreparedCurrentManualDispatch::ScopePrepared(Box::new(
                PreparedCurrentManualExecution {
                    execution,
                    record,
                    prompt,
                    definition: candidate.definition,
                    owner: source.owner,
                    repository,
                    access: selected_access,
                    claim: source.lease,
                    work,
                },
            ))),
            Err(refusal) => {
                // The existing marked protection is retained on Work drop.
                // The refusal is not a terminal or cessation observation.
                Ok(PreparedCurrentManualDispatch::StartUnconfirmed {
                    record: Box::new(record),
                    refusal,
                })
            }
        }
    }

    async fn select_current_routine(
        &self,
        lifecycle: &Lifecycle,
        git: &GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        request: CurrentSelectionRequest<'_>,
    ) -> Result<LockedCurrentRoutineDispatch, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let original = gate.current_source(lifecycle, address, descriptor, None)?;
        // Same ordering as project opening/closing: retain the existing
        // project service boundary, then the actual repository lock.
        let project_guard = self
            .lifecycle_gate(&original.owner.project_path)
            .lock_owned()
            .await;
        let current_at = |held: Option<&HeldRoutineDiscovery<'_>>| -> Result<CurrentSource, CurrentRoutinePreflightError> {
            let source = gate.current_source(lifecycle, address, descriptor, held)?;
            if !original.matches(&source) {
                return Err(denied());
            }
            Ok(source)
        };
        let current = || current_at(None);
        let source = current()?;
        let repository = mutation_repository(git, &source.owner).await?;
        let cli = git.require_cli().map_err(AppError::from)?;
        let verify_repository = || async {
            if resolve_repository(&cli, &repository)
                .await
                .map_err(AppError::from)?
                != repository
            {
                return Err(denied());
            }
            Ok::<_, CurrentRoutinePreflightError>(())
        };
        // A registered source whose actual Git root is elsewhere cannot
        // borrow the authorization of a repository outside its locked root.
        verify_repository().await?;
        let repo_guard = git.get_lock(&repository).await.lock_owned().await;
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let target = RoutineMutationRuntime::new(git, access, &access_path, false);
        let owner = service::revalidate_owner(&target, &source.owner, &repository).await?;
        verify_repository().await?;
        if current()?.owner.owner_root != owner.owner_root {
            return Err(denied());
        }
        // This is the ordinary, claimed/index-ready cached store hold.
        // Never call the startup recovery hold or open/create a cache here.
        let store = self
            .routines()
            .hold_verified_discovery_store(&owner.index_key, &owner.space_path)
            .await?;
        let not_eligible = |message| {
            LockedCurrentRoutineDispatch::NotReady(CurrentRoutineDispatch::blocked(
                RoutineDispatchBlockedCode::InvalidRoutine,
                message,
            ))
        };
        let automatic = matches!(&request, CurrentSelectionRequest::Automatic(_));
        let consent = || authority::read_key(&owner.space_path, &owner.identity());
        let selected_event =
            if let CurrentSelectionRequest::Automatic(CurrentAutomaticRoutineRequest::Event {
                queue_key,
            }) = &request
            {
                let event = store
                    .next_pending_automatic_event(&owner.descriptor.owner_path)
                    .await?;
                current()?;
                let Some(event) = event.filter(|event| event.queue_key.as_str() == *queue_key)
                else {
                    return Ok(not_eligible("No matching current pending event"));
                };
                Some(event)
            } else {
                None
            };
        let request = match request {
            CurrentSelectionRequest::Neutral(request) => request,
            CurrentSelectionRequest::Automatic(CurrentAutomaticRoutineRequest::Scheduled {
                routine_id,
            }) => CurrentRoutineDispatchRequest::Scheduled { routine_id },
            CurrentSelectionRequest::Automatic(CurrentAutomaticRoutineRequest::Event {
                ..
            }) => CurrentRoutineDispatchRequest::Event(selected_event.as_ref().ok_or_else(denied)?),
        };
        let selection = request.selection();
        if matches!(&request, CurrentRoutineDispatchRequest::Event(event)
            if event.owner_path != owner.descriptor.owner_path)
        {
            return Err(denied());
        }
        let snapshot = service::discover_owner(&owner)
            .await
            .map_err(AppError::from)?;
        let recheck_selection = || async {
            service::revalidate_owner(&target, &owner, &repository).await?;
            verify_repository().await?;
            let fresh = service::discover_owner(&owner)
                .await
                .map_err(AppError::from)?;
            // The exact parsed catalog (including executor diagnostics)
            // must still be current. It is not evidence to recompute a
            // different winner on behalf of an automatic claim.
            if !service::same_dispatch_catalog(&fresh, &snapshot) {
                return Err(denied());
            }
            current()?;
            store.recheck_incarnation()?;
            Ok::<_, CurrentRoutinePreflightError>(())
        };
        let selected = select_dispatch_candidate(&snapshot, &selection);
        let candidate = match selected {
            RoutineDispatchSelection::Ready(candidate) => *candidate,
            RoutineDispatchSelection::Blocked {
                code,
                message,
                current_fingerprint,
            } => {
                recheck_selection().await?;
                return Ok(LockedCurrentRoutineDispatch::NotReady(
                    CurrentRoutineDispatch::Blocked {
                        code,
                        message,
                        current_fingerprint,
                        refusal: None,
                    },
                ));
            }
        };
        // Read only the original actual coordination, before the readiness
        // waits. No baseline, skipped occurrence or queue advancement.
        let accepted_at = chrono::Utc::now();
        let selected_coordination = if automatic {
            if !consent()? {
                return Ok(not_eligible(
                    "Automatic Routine consent is not enabled for this owner",
                ));
            }
            let coordination = match &request {
                CurrentRoutineDispatchRequest::Scheduled { routine_id } => {
                    let Some(expected) = store
                        .automatic_schedule_state(&owner.descriptor.owner_path, routine_id)
                        .await?
                    else {
                        return Ok(not_eligible("No current saved schedule"));
                    };
                    AutomaticCoordination::due_schedule(
                        &candidate.definition,
                        &candidate.execution_fingerprint,
                        &expected,
                        accepted_at,
                    )?
                }
                CurrentRoutineDispatchRequest::Event(event) => {
                    let RoutineTrigger::Event { event: kind, .. } = &candidate.definition.trigger
                    else {
                        return Err(denied());
                    };
                    let payload: CollectionEventPayload = serde_json::from_str(&event.payload_json)
                        .map_err(|error| RoutineStoreError::General(error.to_string()))?;
                    if Path::new(&payload.repository_path)
                        .canonicalize()
                        .as_ref()
                        .ok()
                        != Some(&owner.space_path)
                    {
                        return Ok(not_eligible("Pending event is from another Space"));
                    }
                    Some((
                        AutomaticCoordination::Event {
                            queue_key: event.queue_key.clone(),
                            event_key: event.event_key.clone(),
                        },
                        RoutineExecutionTrigger::Event {
                            event: *kind,
                            entry_path: payload.item_path,
                        },
                    ))
                }
                _ => return Err(denied()),
            };
            recheck_selection().await?;
            let Some(coordination) = coordination else {
                return Ok(not_eligible("No current due automatic occurrence"));
            };
            Some(coordination)
        } else {
            None
        };
        let fingerprint = snapshot
            .routines
            .iter()
            .find(|item| item.routine_id.as_deref() == Some(candidate.routine_id.as_str()))
            .ok_or_else(denied)?
            .fingerprint
            .clone();
        // The shared access owner may also enlist an already scoped
        // VersionWork during mutation. Neutral preparation only observes
        // its local authorization, never enlists an inherited turn.
        let authorize = || {
            VersionWork::unscoped(authorize_mutation_snapshot(
                git,
                access,
                &access_path,
                &repository,
            ))
        };
        let access_snapshot = match authorize().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                recheck_selection().await?;
                return Ok(LockedCurrentRoutineDispatch::NotReady(
                    CurrentRoutineDispatch::blocked(
                        RoutineDispatchBlockedCode::RepositoryAccessDenied,
                        error.to_string(),
                    ),
                ));
            }
        };
        let selected_repository_id = if automatic {
            let Some(id) = access
                .routine_repository_id(&cli, &repository, &access_snapshot)
                .await
                .map_err(AppError::from)?
            else {
                return Ok(LockedCurrentRoutineDispatch::NotReady(
                    CurrentRoutineDispatch::blocked(
                        RoutineDispatchBlockedCode::RepositoryAccessDenied,
                        "No current automatic repository identity",
                    ),
                ));
            };
            Some(id)
        } else {
            None
        };
        let read_blocker = || async {
            recheck_selection().await?;
            let blocker = Box::pin(gate.owner.current_routine_clearance_blocker(
                &gate.host,
                lifecycle,
                &source.lease,
                &source.owner.project_path,
                RoutineClearanceSource {
                    project_id: &address.project_id,
                    owner: &owner.descriptor,
                    routine_id: &candidate.routine_id,
                    runtime: RoutineExecutionOwner {
                        machine_id: address.machine_id,
                        instance_id: gate.host.identity().instance_id,
                    },
                    physical: &source.binding,
                },
                &store,
                |held| current_at(Some(held)).is_ok(),
            ))
            .await;
            current()?;
            let blocker = blocker.map_err(|error| match error {
                RoutineDiscoveryError::Store(store) => CurrentRoutinePreflightError::Store(store),
                _ => denied(),
            })?;
            Ok::<_, CurrentRoutinePreflightError>(blocker.map(|blocker| {
                let exact = |record: &RoutineRunRecord| {
                    record.admission.as_ref().is_some_and(|run| {
                        run.project_id == address.project_id
                            && run.owner == owner.descriptor
                            && run.runtime.machine_id == address.machine_id
                    })
                };
                match blocker {
                    RoutineClearanceBlocker::Existing(RoutineAdmissionBlocker::Nonterminal(
                        run,
                    )) if exact(&run)
                        && lifecycle.has_current_routine_work(address, &run, &source.lease) =>
                    {
                        CurrentRoutineDispatch::AlreadyRunning(run)
                    }
                    RoutineClearanceBlocker::Existing(
                        RoutineAdmissionBlocker::RetainedExecutionFence(run),
                    ) if exact(&run) => {
                        CurrentRoutineDispatch::Fenced(CurrentRoutineFence::RetainedExecution(run))
                    }
                    RoutineClearanceBlocker::ClearancePending(run) if exact(&run) => {
                        CurrentRoutineDispatch::Fenced(CurrentRoutineFence::ClearancePending(run))
                    }
                    RoutineClearanceBlocker::Existing(
                        RoutineAdmissionBlocker::PendingAutomaticIntent,
                    ) => {
                        CurrentRoutineDispatch::Fenced(CurrentRoutineFence::PendingAutomaticIntent)
                    }
                    _ => CurrentRoutineDispatch::Fenced(CurrentRoutineFence::Unknown),
                }
            }))
        };
        if let Some(blocker) = read_blocker().await? {
            return Ok(LockedCurrentRoutineDispatch::NotReady(blocker));
        }
        let action = match (&candidate.definition.action, &request) {
            (RoutineAction::RunAgent { .. }, _) => {
                match executor_readiness(
                    setup,
                    &owner,
                    candidate.executor.as_deref(),
                    Default::default(),
                )
                .await
                {
                    Readiness::Ready(mut ready) => {
                        // Custom readiness resolves its command in the
                        // device's Settings context. The selected Routine
                        // session cwd is the actual resolved launch Space;
                        // the protected process owner must retain that same
                        // cwd in the plan, not the Settings/home directory.
                        let cwd = PathBuf::from(&ready.executor.launch_space_path)
                            .canonicalize()
                            .map_err(|_| denied())?;
                        if cwd != owner.space_path {
                            return Err(denied());
                        }
                        ready.launch.cwd = cwd;
                        CurrentRoutineAction::RunAgent(ready)
                    }
                    Readiness::Blocked {
                        code,
                        message,
                        refusal,
                    } => {
                        recheck_selection().await?;
                        return Ok(LockedCurrentRoutineDispatch::NotReady(
                            CurrentRoutineDispatch::Blocked {
                                code,
                                message,
                                refusal,
                                current_fingerprint: None,
                            },
                        ));
                    }
                }
            }
            (
                RoutineAction::UpdateProperties { .. },
                CurrentRoutineDispatchRequest::Event(event),
            ) => {
                let Some(mutation_paths) =
                    property_dispatch_paths(&owner, event, &candidate.definition)
                else {
                    recheck_selection().await?;
                    return Ok(LockedCurrentRoutineDispatch::NotReady(
                        CurrentRoutineDispatch::blocked(
                            RoutineDispatchBlockedCode::UnsupportedAction,
                            "update_properties requires a live trigger entry and valid mutation paths",
                        ),
                    ));
                };
                // No unlocked second repository may silently enter the
                // selected action. Actual multi-path authorization remains
                // the existing property mutation owner at dispatch.
                ensure_mutation_paths_were_authorized(&mutation_paths).map_err(AppError::from)?;
                for path in &mutation_paths {
                    if svode_core::git::access::local_repository_root(path)
                        .map_err(AppError::from)?
                        != repository
                    {
                        return Err(denied());
                    }
                }
                CurrentRoutineAction::UpdateProperties { mutation_paths }
            }
            _ => return Err(denied()),
        };
        // Reobserve current owner/repository, exact definition (both
        // fingerprints), ready values, access and durable blockers after
        // all readiness awaits. No returned plan is a grant of authority.
        recheck_selection().await?;
        match (&action, &request) {
            (CurrentRoutineAction::RunAgent(ready), _) => {
                if resolve_current_executor(setup, &owner, candidate.executor.as_deref())
                    != ExecutorResolution::Resolved(ready.executor.clone())
                {
                    return Err(denied());
                }
            }
            (
                CurrentRoutineAction::UpdateProperties { mutation_paths },
                CurrentRoutineDispatchRequest::Event(event),
            ) => {
                if property_dispatch_paths(&owner, event, &candidate.definition).as_ref()
                    != Some(mutation_paths)
                {
                    return Err(denied());
                }
            }
            _ => return Err(denied()),
        }
        let current_access = match authorize().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                recheck_selection().await?;
                return Ok(LockedCurrentRoutineDispatch::NotReady(
                    CurrentRoutineDispatch::blocked(
                        RoutineDispatchBlockedCode::RepositoryAccessDenied,
                        error.to_string(),
                    ),
                ));
            }
        };
        if current_access != access_snapshot {
            return Err(denied());
        }
        if let Some(blocker) = read_blocker().await? {
            return Ok(LockedCurrentRoutineDispatch::NotReady(blocker));
        }
        let automatic = if let Some((coordination, trigger)) = selected_coordination {
            let repository_id = selected_repository_id.ok_or_else(denied)?;
            if access
                .routine_repository_id(&cli, &repository, &current_access)
                .await
                .map_err(AppError::from)?
                .as_ref()
                != Some(&repository_id)
            {
                return Err(denied());
            }
            // Readiness includes the actual launch plan. Reobserve it, not
            // only the Actor's portable reference, after authorization waits.
            let (executor, launch_id) = match &action {
                CurrentRoutineAction::RunAgent(selected) => {
                    let Readiness::Ready(mut fresh) = executor_readiness(
                        setup,
                        &owner,
                        candidate.executor.as_deref(),
                        Default::default(),
                    )
                    .await
                    else {
                        return Err(denied());
                    };
                    let cwd = PathBuf::from(&fresh.executor.launch_space_path)
                        .canonicalize()
                        .map_err(|_| denied())?;
                    fresh.launch.cwd.clone_from(&cwd);
                    if cwd != owner.space_path
                        || fresh.executor != selected.executor
                        || fresh.launch != selected.launch
                    {
                        return Err(denied());
                    }
                    (
                        RoutineExecutionAgent::Agent {
                            actor_id: selected.executor.actor_reference.clone(),
                            agent: Some(selected.launch.agent.clone()),
                        },
                        Some(ulid::Ulid::new().to_string().to_ascii_lowercase()),
                    )
                }
                CurrentRoutineAction::UpdateProperties { .. } => {
                    (RoutineExecutionAgent::Runtime, None)
                }
            };
            let metadata = RoutineRunAdmission {
                project_id: address.project_id.clone(),
                owner: owner.descriptor.clone(),
                runtime: RoutineExecutionOwner {
                    machine_id: address.machine_id,
                    instance_id: gate.host.identity().instance_id,
                },
                executor,
                trigger,
                initiator: RoutineRunInitiator::Automatic {
                    participant_id: gate.host.identity().owner().participant_id,
                },
                boot_witness: None,
                execution_scope_id: None,
                property_owner_boot_witness: None,
            };
            let run_id = ulid::Ulid::new().to_string().to_ascii_lowercase();
            let admission = AutomaticAdmission::new(
                &repository_id,
                coordination,
                NewAdmittedRoutineRun {
                    routine_run_id: &run_id,
                    routine_id: &candidate.routine_id,
                    definition_fingerprint: &candidate.execution_fingerprint,
                    definition: &candidate.definition,
                    admission: &metadata,
                    operation_key: None,
                    launch_id: launch_id.as_deref(),
                    accepted_at,
                },
            )?;
            if authorize().await? != current_access
                || access
                    .routine_repository_id(&cli, &repository, &current_access)
                    .await
                    .map_err(AppError::from)?
                    .as_ref()
                    != Some(&repository_id)
            {
                return Err(denied());
            }
            if let Some(blocker) = read_blocker().await? {
                return Ok(LockedCurrentRoutineDispatch::NotReady(blocker));
            }
            if !store
                .automatic_coordination_is_current(&admission, selected_event.as_ref())
                .await?
            {
                return Ok(not_eligible("Automatic coordination changed or is invalid"));
            }
            // Reject a different nominal slot or a slot that is no longer
            // eligible after waits; do not silently adopt the later winner.
            if let AutomaticCoordination::Schedule { expected, .. } = admission.coordination() {
                let due = AutomaticCoordination::due_schedule(
                    &candidate.definition,
                    &candidate.execution_fingerprint,
                    expected,
                    chrono::Utc::now(),
                )?;
                if !due.is_some_and(|(_, trigger)| trigger == metadata.trigger) {
                    return Ok(not_eligible("Automatic schedule occurrence changed"));
                }
            }
            if !consent()? {
                return Ok(not_eligible("Automatic Routine consent changed"));
            }
            current()?;
            store.recheck_incarnation()?;
            if !service::matches_dispatch_catalog(&owner, &snapshot)
                || !access
                    .routine_access_is_current(&repository, &current_access)
                    .map_err(AppError::from)?
                || svode_core::git::access::local_repository_root(&owner.space_path)
                    .map_err(AppError::from)?
                    != repository
            {
                return Err(denied());
            }
            match (&action, &request) {
                (CurrentRoutineAction::RunAgent(ready), _)
                    if resolve_current_executor(setup, &owner, candidate.executor.as_deref())
                        == ExecutorResolution::Resolved(ready.executor.clone())
                        && owner.space_path.canonicalize().as_ref().ok()
                            == Some(&ready.launch.cwd) => {}
                (
                    CurrentRoutineAction::UpdateProperties { mutation_paths },
                    CurrentRoutineDispatchRequest::Event(event),
                ) if property_dispatch_paths(&owner, event, &candidate.definition).as_ref()
                    == Some(mutation_paths)
                    && mutation_paths.iter().all(|path| {
                        svode_core::git::access::local_repository_root(path)
                            .is_ok_and(|root| root == repository)
                    }) => {}
                _ => return Err(denied()),
            }
            Some(CurrentAutomaticIntent {
                admission,
                event: selected_event,
            })
        } else {
            None
        };
        let database = store.incarnation();
        // The marked writer takes the same per-key store lock. Keep the
        // project/repository guards but never carry this neutral read hold
        // into the marked admission.
        drop(store);
        Ok(LockedCurrentRoutineDispatch::Ready(Box::new(
            LockedCurrentRoutineReady {
                ready: Box::new(CurrentRoutineReady {
                    address: address.clone(),
                    source,
                    database,
                    candidate,
                    fingerprint,
                    repository,
                    access: current_access,
                    action,
                }),
                catalog: snapshot,
                automatic,
                project: project_guard,
                repository: repo_guard,
            },
        )))
    }
}
