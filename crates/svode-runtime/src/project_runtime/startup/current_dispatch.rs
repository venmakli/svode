//! Current Routine selection from the same elected server, live startup
//! gate, physical claim, repository lock and verified cache. A neutral
//! observation grants no admission; actual manual and automatic
//! dispatch consume the same locked selection and existing marked writer.

use super::*;
use crate::{
    Connection, Projection, RuntimeError,
    channel::{OperationKey, RequestAddress},
    error::AppError,
    git::service::GitService,
    lifecycle::{CurrentManualOperation, Work, WorkLease},
    routine_execution::{
        boot_witness::{
            PreparedRemoteRefusal, PreparedRoutineAdmissionError, RoutinePromptProducer,
        },
        dispatch_preflight::{
            Readiness, ReadyExecutor, executor_readiness, property_dispatch_paths,
            resolve_current_executor, setting_values,
        },
        property_action::{
            AdmittedPreparedPropertyExecution, PROPERTY_ACTION_WORK_OPERATION,
            PreparedPropertyRefusal, PreparedPropertyResult, PropertyActionError,
            admit_current_property_action,
        },
    },
    routines::host::{RoutineMutationRuntime, authorize_mutation_snapshot, mutation_repository},
};
use crate::{
    agent_sessions::{
        begin_accepted_work_origin, bind_session_origin, matches_accepted_work_origin,
    },
    identity::AcceptedHostWorkWitness,
    lifecycle::RoutineWorkProtection,
    routine_execution::original_turn::{OriginalObservation, OriginalTurn, OriginalWait},
};
use svode_agents::{AgentRuntime, ConnectionLease, identity::SessionKey};
use svode_agents::{
    AgentRuntimeError, LaunchRefused, LaunchValues,
    host::{AgentSetupHost, sessions::AgentSessionHost},
    prompt::PromptPart,
    registry::{AdapterRuntimeRegistry, ManualRoutineLaunchInput},
};
use svode_core::{
    agent_actors::executor::ExecutorResolution,
    git::{
        access::{
            ACCESS_STORE_FILE, PhysicalRoutineRepository, RepositoryAccessSnapshot,
            RepositoryAccessStatus, ensure_mutation_paths_were_authorized, resolve_repository,
        },
        cli::GitCli,
        state::GitRuntime,
        version_context::VersionWork,
    },
    routines::{
        authority,
        automatic_admission::{AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination},
        boot_witness::RoutineBootScope,
        dispatch::{
            RoutineDispatchCandidate, RoutineDispatchRequest, RoutineDispatchSelection,
            select_dispatch_candidate,
        },
        model::{
            ResolvedRoutineOwner, RoutineAction, RoutineCatalogSnapshot, RoutineDefinition,
            RoutineDispatchBlockedCode, RoutineExecutionAgent, RoutineExecutionOwner,
            RoutineExecutionTrigger, RoutineHistoryCursor, RoutineHistoryPage,
            RoutineHistorySource, RoutineLaunchRefusal, RoutineManualProjection,
            RoutineManualRequest, RoutineOwnerInputKind, RoutineRunAdmission, RoutineRunInitiator,
            RoutineRunRecord, RoutineTrigger,
        },
        observation::CollectionEventPayload,
        operational::{
            NewAdmittedRoutineRun, QueuedRoutineEvent, RoutineAdmissionBlocker,
            RoutineRunAdmitResult, RoutineRunChangeResult,
        },
        service,
        store_state::ScopedManualKeyRead,
    },
    runtime::identity::CallerIdentity,
};
use svode_core::{
    git::access::PreparedRoutineRepository,
    routines::{
        automatic_admission::{CurrentAutomaticAction, CurrentAutomaticResult},
        lifecycle::ExecutionEvidence,
        operational::read_run_by_id,
    },
};

// Only the actual accepting host maps its authenticated projection into
// the immutable, transport-free Routine request metadata.
fn manual_projection(caller: &Connection) -> RoutineManualProjection {
    match caller.projection() {
        Projection::Interface => RoutineManualProjection::Interface,
        Projection::Agent => RoutineManualProjection::Agent,
    }
}

fn agent_manual_recheck_error(
    error: crate::project_sessions::ProtectedSessionError,
) -> CurrentManualDispatchError {
    match error {
        crate::project_sessions::ProtectedSessionError::Work(error) => {
            CurrentManualDispatchError::Work(error)
        }
        _ => CurrentRoutinePreflightError::SourceUnavailable.into(),
    }
}

#[derive(Clone, Copy)]
enum ManualDispatchCaller<'a> {
    LocalInterface {
        caller: &'a Connection,
        operation: OperationKey,
    },
    AdmittedLocalAgent {
        request: &'a crate::project_sessions::AdmittedLocalMcpRequest,
        operation: OperationKey,
    },
}

impl ManualDispatchCaller<'_> {
    fn operation(self) -> OperationKey {
        match self {
            Self::LocalInterface { operation, .. } | Self::AdmittedLocalAgent { operation, .. } => {
                operation
            }
        }
    }

    fn projection(self) -> RoutineManualProjection {
        match self {
            Self::LocalInterface { caller, .. } => manual_projection(caller),
            Self::AdmittedLocalAgent { .. } => RoutineManualProjection::Agent,
        }
    }

    fn identity(self, gate: &StartupGate) -> CallerIdentity {
        match self {
            Self::LocalInterface { caller, .. } => caller.identity(),
            Self::AdmittedLocalAgent { .. } => gate.host.identity().owner(),
        }
    }

    fn is_sync_current(self, lifecycle: &Lifecycle, gate: &StartupGate) -> bool {
        match self {
            Self::LocalInterface { caller, .. } => caller.is_current_local_interface(&gate.host),
            Self::AdmittedLocalAgent { request, .. } => {
                // Physical/discovery continuity is verified outside the held
                // discovery transaction by `verify_async_current` and inside
                // it by `with_verified_marked_store_then`; never re-acquire
                // the non-blocking `"p"` discovery lock from `still_current`.
                request.uses_served_index()
                    && request.matches_work(lifecycle)
                    && request
                        .managed_origin()
                        .is_none_or(|(origin, _)| origin.routine().is_none())
            }
        }
    }

    async fn verify_async_current(
        self,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        gate: &StartupGate,
    ) -> Result<(), CurrentManualDispatchError> {
        match self {
            Self::LocalInterface { caller, .. } => {
                if caller.is_current_local_interface(&gate.host) {
                    Ok(())
                } else {
                    Err(CurrentManualDispatchError::CallerUnavailable)
                }
            }
            Self::AdmittedLocalAgent { request, .. } => {
                if request
                    .managed_origin()
                    .is_some_and(|(origin, _)| origin.routine().is_some())
                {
                    return Err(CurrentManualDispatchError::CallerUnavailable);
                }
                if !request.uses_served_index() {
                    return Err(CurrentRoutinePreflightError::SourceUnavailable.into());
                }
                runtime
                    .recheck_admitted_managed_invocation(lifecycle, request)
                    .await
                    .map_err(agent_manual_recheck_error)?;
                if !request.matches_work(lifecycle) {
                    return Err(CurrentManualDispatchError::CallerUnavailable);
                }
                Ok(())
            }
        }
    }
}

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
        self.automatic.admission.selected_event()
    }
}

/// Bound to the original selection under its project/repository guards.
/// The verified neutral read hold is released before a later marked owner.
struct CurrentAutomaticIntent {
    admission: AutomaticAdmission,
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
pub enum PreparedCurrentManualDispatch<'a> {
    /// The exact original durable record; no new action was prepared.
    Existing(Box<RoutineRunRecord>),
    NotReady(CurrentRoutineDispatch),
    Refused {
        refusal: CurrentManualAdmissionRefusal,
        never_started_cleared: bool,
    },
    StartUnconfirmed {
        record: Box<RoutineRunRecord>,
        refusal: LaunchRefused,
    },
    ScopePrepared(Box<PreparedCurrentManualExecution<'a>>),
}

pub enum CurrentManualAdmissionRefusal {
    Ordinary(Box<RoutineRunAdmitResult>),
    ClearancePending(Box<RoutineRunRecord>),
}

pub type PreparedCurrentManualExecution<'a> = PreparedCurrentRoutineExecution<'a>;

/// Original one-shot scoped execution, with the original accepted Work and
/// claim (not a second admission). The next slice must consume this actual
/// handoff for the Git Work, prompt and settlement task.
pub struct PreparedCurrentRoutineExecution<'a> {
    custody: Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
    record: RoutineRunRecord,
    prompt: String,
    selected: CurrentAcpSelection,
    host: CurrentAcpHost<'a>,
    origin: CurrentAcpOrigin<'a>,
    work: WorkLease,
    agents: AgentRuntime,
    connection: ConnectionLease,
    session: SessionKey,
    protection: RoutineWorkProtection,
    scope: RoutineBootScope,
    generation: uuid::Uuid,
    #[cfg(feature = "test-support")]
    link_wait: Option<Arc<tokio::sync::Notify>>,
}

struct CurrentAcpHost<'a> {
    runtime: &'a Arc<ProjectRuntime>,
    lifecycle: &'a Lifecycle,
    git: &'a Arc<GitService>,
    access: &'a RepositoryAccessState,
    setup: &'a AgentSetupHost,
}

enum CurrentAcpOrigin<'a> {
    Manual {
        caller: CallerIdentity,
        operation: OperationKey,
        request: RoutineManualRequest,
        physical: PhysicalRoutineRepository,
    },
    Automatic(
        Box<CurrentAutomaticAction>,
        Box<PreparedRoutineRepository<'a>>,
    ),
}

impl CurrentAcpOrigin<'_> {
    fn authority_current(
        &self,
        gate: &StartupGate,
        source: &SelectedRoutineSource,
        record: &RoutineRunRecord,
    ) -> bool {
        match self {
            Self::Manual {
                caller,
                operation,
                request,
                ..
            } => {
                *caller == gate.host.identity().owner()
                    && operation.instance_id == gate.host.identity().instance_id
                    && record.operation_key == Some(operation.key)
                    && record.admission.as_ref().is_some_and(|admission| {
                        admission.trigger == RoutineExecutionTrigger::Manual
                            && admission.initiator
                                == RoutineRunInitiator::Explicit { caller: *caller }
                            && admission.manual_request.as_ref() == Some(request)
                            && matches!(
                                request.projection,
                                RoutineManualProjection::Interface | RoutineManualProjection::Agent
                            )
                            && request
                                .expected_fingerprint
                                .as_ref()
                                .is_none_or(|expected| {
                                    source.catalog.routines.iter().any(|item| {
                                        item.routine_id.as_deref() == Some(&record.routine_id)
                                            && &item.fingerprint == expected
                                    })
                                })
                    })
            }
            Self::Automatic(..) => authority::read_key(
                &source.source.owner.space_path,
                &source.source.owner.identity(),
            )
            .unwrap_or(false),
        }
    }
}

impl CurrentAcpHost<'_> {
    fn gate(&self) -> &Arc<StartupGate> {
        // Constructed only by the actual elected, current source path.
        self.runtime
            .startup
            .as_ref()
            .expect("original startup gate")
    }

    fn selection_current(
        &self,
        selected: &CurrentAcpSelection,
        origin: &CurrentAcpOrigin<'_>,
        record: &RoutineRunRecord,
    ) -> bool {
        let source = &selected.common;
        selected.matches_current_definition(self.setup)
            && source
                .matches_source(self.gate(), self.lifecycle, &source.source.owner.descriptor)
                .unwrap_or(false)
            && self
                .access
                .routine_access_is_current(&source.repository, &source.access)
                .unwrap_or(false)
            && origin.authority_current(self.gate(), source, record)
    }

    async fn verify_selection(
        &self,
        selected: &CurrentAcpSelection,
        origin: &CurrentAcpOrigin<'_>,
        record: &RoutineRunRecord,
    ) -> Result<(), CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let source = &selected.common;
        if !self.selection_current(selected, origin, record) {
            return Err(denied());
        }
        let cli = selected
            .revalidate(
                self.gate(),
                self.lifecycle,
                self.git.runtime(),
                self.access,
                self.setup,
                &source.source.owner.descriptor,
            )
            .await?;
        if let CurrentAcpOrigin::Manual { physical, .. } = origin
            && PhysicalRoutineRepository::observe(cli, &source.source.owner.space_path)
                .await
                .map_err(AppError::from)?
                != *physical
        {
            return Err(denied());
        }
        let store = self
            .runtime
            .routines()
            .hold_verified_discovery_store(
                &source.source.owner.index_key,
                &source.source.owner.space_path,
            )
            .await?;
        if store.incarnation() != source.database {
            return Err(denied());
        }
        drop(store);
        if !self.selection_current(selected, origin, record) {
            return Err(denied());
        }
        Ok(())
    }
}

/// Accepted is only the actual original scoped prompt admission, not the
/// eventual history outcome, cessation or a public Launched response.
/// The next settlement owner consumes the existing execution and Git group.
pub enum CurrentRoutinePromptResult<'a> {
    Accepted(Box<AcceptedCurrentRoutineExecution>),
    Refused(Box<CurrentRoutinePromptRefusal<'a>>),
}

/// Authority for a single publication. Never retains the Work lease or the
/// terminal receiver. An open chat is insufficient to use this authority.
pub(crate) struct CurrentRoutineExecutionCustody {
    pub(crate) accepted: AcceptedHostWorkWitness,
    pub(crate) version_work: Option<VersionWork>,
    database: DatabaseIncarnation,
}

impl CurrentRoutineExecutionCustody {
    pub(crate) async fn validate(
        &self,
        producer: &RoutinePromptProducer,
        gate: &StartupGate,
        claim: &ProjectLease,
        runtime: &ProjectRuntime,
    ) -> Result<(), RoutineBootRecoveryError> {
        let denied = || RoutineBootRecoveryError::WrongScope;
        let scope = producer.scope();
        let (source, _) = resolve_registered_routine_source(
            &gate.host,
            &gate.owner,
            claim,
            &scope.project_id,
            scope.runtime.machine_id,
            &scope.owner,
        )?;
        let store = runtime
            .routines()
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await?;
        let row = store
            .read_run(&scope.routine_run_id)
            .await?
            .ok_or_else(denied)?;
        if self.database != store.incarnation()
            || self.accepted.work_id() != producer.work_id()
            || row.routine_id != scope.routine_id
            || row.launch_id != scope.launch_id
            || row.source_session_id.as_ref() != Some(&producer.session().session_id)
            || row.source != producer.session().agent
            || row.terminal_status.is_some()
            || !row.admission.is_some_and(|a| {
                a.project_id == scope.project_id
                    && a.runtime == scope.runtime
                    && a.owner == scope.owner
            })
            || !matches_accepted_work_origin(&gate.host, &self.accepted, producer.session())
                .unwrap_or(false)
            || !matches!(producer.evidence(), ExecutionEvidence::OriginalTurn(_))
        {
            return Err(denied());
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct CurrentRoutineTaskOutcome {
    pub ordinary: Option<RoutineRunChangeResult>,
}

/// The server task retains the only result and the original physical claim.
/// Reopening a replaced database cannot grant settlement authority.
struct PendingSettlement {
    turn: OriginalTurn,
    runtime: Arc<ProjectRuntime>,
    claim: ProjectLease,
    scope: RoutineBootScope,
    database: DatabaseIncarnation,
    protection: RoutineWorkProtection,
}

impl PendingSettlement {
    async fn settle(&mut self) -> Result<(), RoutineBootRecoveryError> {
        if !self.turn.finalizing() {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        self.protection.deactivate_producer();
        let gate = self
            .runtime
            .startup
            .as_ref()
            .ok_or(RoutineBootRecoveryError::WrongScope)?;
        let (source, _) = resolve_registered_routine_source(
            &gate.host,
            &gate.owner,
            &self.claim,
            &self.scope.project_id,
            self.scope.runtime.machine_id,
            &self.scope.owner,
        )?;
        let pool = self
            .runtime
            .routines()
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await?;
        let store = self
            .runtime
            .routines()
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await?;
        if store.incarnation() != self.database {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        self.turn
            .settle_checked(&pool, || {
                store.recheck_incarnation()?;
                resolve_registered_routine_source(
                    &gate.host,
                    &gate.owner,
                    &self.claim,
                    &self.scope.project_id,
                    self.scope.runtime.machine_id,
                    &self.scope.owner,
                )
                .map(|_| ())
                .map_err(|_| RoutineStoreError::General("Routine source changed".into()))
            })
            .await?;
        Ok(())
    }

    async fn persist(&mut self) {
        let mut delay = std::time::Duration::from_millis(100);
        while let Err(error) = self.settle().await {
            tracing::warn!(%error,run=%self.scope.routine_run_id,"Retrying Routine result persistence");
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(std::time::Duration::from_secs(10));
        }
    }

    async fn settle_refusal(mut self) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        if let Err(error) = self.settle().await {
            tokio::spawn(async move {
                self.persist().await;
            });
            return Err(error);
        }
        Ok(RoutineRunChangeResult::Applied)
    }
}

pub struct AcceptedCurrentRoutineExecution {
    pending: PendingSettlement,
    git_key: Arc<str>,
    turn_id: String,
}

impl AcceptedCurrentRoutineExecution {
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }
    pub fn git_key(&self) -> &str {
        &self.git_key
    }

    pub async fn begin_terminal_wait(&mut self) -> Result<OriginalWait, RoutineBootRecoveryError> {
        self.pending
            .turn
            .take_wait()
            .ok_or(RoutineBootRecoveryError::TurnUnavailable)
    }
    pub async fn complete_terminal_wait(
        &mut self,
        observation: OriginalObservation,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        self.pending.turn.complete(observation)?;
        self.pending.settle().await?;
        Ok(Some(RoutineRunChangeResult::Applied))
    }
    pub async fn observe_terminal(
        &mut self,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        if let Some(wait) = self.pending.turn.take_wait() {
            self.pending.turn.complete(wait.observe().await)?;
        }
        self.pending.settle().await?;
        Ok(Some(RoutineRunChangeResult::Applied))
    }
    pub async fn follow_terminal(
        mut self: Box<Self>,
    ) -> Result<CurrentRoutineTaskOutcome, RoutineBootRecoveryError> {
        let result = self.begin_terminal_wait().await?.observe().await;
        self.pending.turn.complete(result)?;
        self.pending.persist().await;
        Ok(CurrentRoutineTaskOutcome {
            ordinary: Some(RoutineRunChangeResult::Applied),
        })
    }
}

pub struct CurrentRoutinePromptRefusal<'a> {
    record: RoutineRunRecord,
    _runtime: &'a ProjectRuntime,
    pub detail: String,
    pub ready_abort: Option<Result<RoutineRunChangeResult, RoutineBootRecoveryError>>,
}
impl CurrentRoutinePromptRefusal<'_> {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }
}

impl<'a> PreparedCurrentRoutineExecution<'a> {
    /// A host task may consume only a prepared handoff of its own actual
    /// placement, not a similar source or another installation's handles.
    pub fn belongs_to_placement(
        &self,
        runtime: &Arc<ProjectRuntime>,
        lifecycle: &Lifecycle,
        git: &Arc<GitService>,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
    ) -> bool {
        Arc::ptr_eq(self.host.runtime, runtime)
            && self.host.lifecycle.same_owner(lifecycle)
            && Arc::ptr_eq(self.host.git, git)
            && std::ptr::eq(self.host.access, access)
            && std::ptr::eq(self.host.setup, setup)
    }

    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn definition(&self) -> &RoutineDefinition {
        &self.selected.common.candidate.definition
    }

    pub fn session(&self) -> svode_agents::identity::SessionKey {
        self.session.clone()
    }
    pub fn work_id(&self) -> u64 {
        self.custody
            .try_lock()
            .expect("unpublished")
            .accepted
            .work_id()
    }

    pub fn owner(&self) -> &ResolvedRoutineOwner {
        &self.selected.common.source.owner
    }

    pub fn repository(&self) -> &Path {
        &self.selected.common.repository
    }

    pub fn access_snapshot(&self) -> &RepositoryAccessSnapshot {
        &self.selected.common.access
    }

    async fn verify_current(&self) -> Result<(), CurrentRoutinePreflightError> {
        self.host
            .verify_selection(&self.selected, &self.origin, &self.record)
            .await?;
        let gate = self.host.gate();
        let custody = self.custody.lock().await;
        let claim = &self.selected.common.source.lease;
        gate.host
            .validate_accepted_agent_work(
                self.host.lifecycle,
                &gate.owner,
                claim,
                &custody.accepted,
            )
            .map_err(|_| CurrentRoutinePreflightError::SourceUnavailable)?;
        if !self.connection.is_open()
            || !matches_accepted_work_origin(&gate.host, &custody.accepted, &self.session)?
            || !self
                .agents
                .session_workdir(&self.session)
                .is_ok_and(|dir| custody.accepted.matches_workdir(&dir))
            || !self
                .host
                .selection_current(&self.selected, &self.origin, &self.record)
        {
            return Err(CurrentRoutinePreflightError::SourceUnavailable);
        }
        Ok(())
    }

    /// Non-owning test observation of this exact allocation, not a Work
    /// id or a new settlement handle. It can detect a retained-entry cycle
    /// after the actual handoff and installation owners have been dropped.
    #[cfg(feature = "test-support")]
    pub fn custody_liveness_for_test(&self) -> impl Fn() -> bool + use<> {
        let witness = Arc::downgrade(&self.custody);
        move || witness.strong_count() != 0
    }

    /// Isolated native fixture observes the actual canonical link writer
    /// wait on this original scope, without modifying its transaction.
    #[cfg(feature = "test-support")]
    pub fn observe_link_wait_for_test(&mut self, notify: Arc<tokio::sync::Notify>) {
        self.link_wait = Some(notify);
    }

    /// Consume the exact elected prepared execution once. The same
    /// original source and committed permit remain attached throughout
    /// Git preparation, the canonical link and actual scoped prompt.
    /// No external route or public dispatch result is established here.
    pub async fn accept_prompt(
        self: Box<Self>,
        observe: impl FnOnce(RoutinePromptProducer) -> Result<(), AgentRuntimeError>,
    ) -> CurrentRoutinePromptResult<'a> {
        let git_start = async {
            self.verify_current().await.map_err(|e| e.to_string())?;
            self.host
                .git
                .routine_began(self.repository())
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        let (key, version_work, refusal) = match git_start {
            Ok((key, work)) => (Some(key), work, None),
            Err(error) => (None, None, Some(error)),
        };
        let claim = self.selected.common.source.lease.clone();
        let held = claim.clone();
        let git = self.host.git.clone();
        let close = key.clone();
        let mut turn = OriginalTurn::new(&self.record, self.work, move || {
            if let Some(key) = close {
                git.end_turn_later_holding(key, Some(Arc::new(held)));
            }
        })
        .expect("fresh unlinked admission");
        let mut turn_id = None;
        let host = &self.host;
        let source = &self.selected.common;
        let owner = &source.source.owner;
        let session = &self.session;
        let dispatch = async {
            if let Some(error) = refusal {
                return Err(error);
            }
            let _project = host
                .runtime
                .lifecycle_gate(&owner.project_path)
                .lock_owned()
                .await;
            let _repository = host
                .git
                .runtime()
                .get_lock(&source.repository)
                .await
                .lock_owned()
                .await;
            let pool = host
                .runtime
                .routines()
                .reopen_current_verified(&owner.index_key, &owner.space_path)
                .await
                .map_err(|e| e.to_string())?;
            let verify = async |linked: bool| {
                let invalid =
                    || RoutineStoreError::General("Routine dispatch source changed".into());
                host.verify_selection(&self.selected, &self.origin, &self.record)
                    .await
                    .map_err(|_| invalid())?;
                let row = read_run_by_id(&pool, &self.record.routine_run_id)
                    .await?
                    .ok_or_else(invalid)?;
                if row.admission != self.record.admission
                    || row.launch_id != self.record.launch_id
                    || row.routine_id != self.record.routine_id
                    || row.definition_fingerprint != self.record.definition_fingerprint
                    || row.terminal_status.is_some()
                    || row.first_prompt_at.is_some()
                    || row.source_session_id.as_ref() != linked.then_some(&session.session_id)
                {
                    return Err(invalid());
                }
                if let CurrentAcpOrigin::Automatic(action, repository) = &self.origin
                    && (!repository
                        .verify_current(action.candidate())
                        .await
                        .unwrap_or(false)
                        || !action.verify(&pool, &row).await?)
                {
                    return Err(invalid());
                }
                let custody = self.custody.lock().await;
                let gate = host.gate();
                gate.host
                    .validate_accepted_agent_work(
                        host.lifecycle,
                        &gate.owner,
                        &claim,
                        &custody.accepted,
                    )
                    .map_err(|_| invalid())?;
                if !self.connection.is_open()
                    || !matches_accepted_work_origin(&gate.host, &custody.accepted, session)
                        .unwrap_or(false)
                    || !host.selection_current(&self.selected, &self.origin, &self.record)
                {
                    return Err(invalid());
                }
                Ok(())
            };
            verify(false).await.map_err(|e| e.to_string())?;
            self.custody.lock().await.version_work = version_work.clone();
            #[cfg(feature = "test-support")]
            if let Some(notify) = &self.link_wait {
                notify.notify_one();
            }
            turn.dispatch(
                &pool,
                &self.agents,
                self.connection.connection(),
                session.clone(),
                &[PromptPart::text(self.prompt.clone())],
                Arc::new(claim.clone()),
                async || verify(true).await,
                |witness| {
                    let custody = self
                        .custody
                        .try_lock()
                        .map_err(|_| AgentRuntimeError::WriterRequired)?;
                    let accepted = &custody.accepted;
                    let generation = accepted
                        .observe_routine_producer(
                            &self.protection,
                            &claim,
                            &self.scope,
                            self.generation,
                        )
                        .ok_or(AgentRuntimeError::WriterRequired)?;
                    let producer = RoutinePromptProducer::original(
                        self.agents.clone(),
                        self.scope.clone(),
                        self.generation,
                        accepted.work_id(),
                        generation,
                        witness,
                    );
                    turn_id = Some(producer.turn_id().to_owned());
                    observe(producer.clone())?;
                    if !self.protection.publish_producer(
                        accepted.agent_work_witness(),
                        &claim,
                        producer,
                        Some(self.custody.clone()),
                    ) {
                        return Err(AgentRuntimeError::WriterRequired);
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|error| error.to_string())
        };
        let result =
            crate::identity::scope_version_work(version_work.clone(), Box::pin(dispatch)).await;
        let mut pending = PendingSettlement {
            turn,
            runtime: host.runtime.clone(),
            claim,
            scope: self.scope,
            database: source.database,
            protection: self.protection,
        };
        match result {
            Ok(()) => {
                CurrentRoutinePromptResult::Accepted(Box::new(AcceptedCurrentRoutineExecution {
                    pending,
                    git_key: key.unwrap().into(),
                    turn_id: turn_id.unwrap(),
                }))
            }
            Err(detail) => {
                pending.turn.abort(self.session);
                let ready_abort = Some(pending.settle_refusal().await);
                CurrentRoutinePromptResult::Refused(Box::new(CurrentRoutinePromptRefusal {
                    record: self.record,
                    _runtime: host.runtime,
                    detail,
                    ready_abort,
                }))
            }
        }
    }
}

/// Actual automatic ACP admission differs from the neutral intent:
/// only the positive one-use action permit and scoped start yield a
/// prepared execution. Keep the existing local and remote arbitration
/// outcomes distinct, especially unresolved CAS and definitive loss.
pub enum PreparedCurrentAutomaticAcpDispatch<'a> {
    NotReady(CurrentRoutineDispatch),
    LocalRefused {
        refusal: CurrentLocalAutomaticRefusal,
        never_started_cleared: bool,
    },
    RemoteRefused {
        refusal: PreparedRemoteRefusal,
        never_started_cleared: bool,
    },
    StartUnconfirmed {
        record: Box<RoutineRunRecord>,
        refusal: LaunchRefused,
    },
    ScopePrepared(Box<PreparedCurrentRoutineExecution<'a>>),
}

/// A positive property result holds the actual original unconsumed
/// one-use action gate; it has not permitted a Page effect or settled.
pub enum PreparedCurrentAutomaticPropertyDispatch<'a> {
    NotReady(CurrentRoutineDispatch),
    LocalRefused {
        refusal: CurrentLocalAutomaticRefusal,
        never_started_cleared: bool,
    },
    RemoteRefused {
        refusal: PreparedRemoteRefusal,
        never_started_cleared: bool,
    },
    Admitted(Box<AdmittedPreparedPropertyExecution<'a>>),
}

pub enum CurrentLocalAutomaticRefusal {
    Ordinary(AutomaticAdmitResult),
    ClearancePending(Box<RoutineRunRecord>),
}

#[derive(Debug, thiserror::Error)]
pub enum CurrentAutomaticDispatchError {
    #[error(transparent)]
    Preflight(#[from] CurrentRoutinePreflightError),
    #[error("Automatic Routine Work refused: {0:?}")]
    Work(RuntimeError),
    #[error(transparent)]
    Preparation(#[from] RoutineBootRecoveryError),
    #[error(transparent)]
    Admission(#[from] PreparedRoutineAdmissionError),
    #[error(transparent)]
    PropertyAdmission(#[from] PropertyActionError),
}

#[derive(Debug, thiserror::Error)]
pub enum CurrentManualDispatchError {
    #[error("Manual Routine caller is not the current accepted local Interface")]
    CallerUnavailable,
    #[error("Manual Routine operation key belongs to another instance or is empty")]
    InvalidOperationKey,
    #[error(transparent)]
    Preflight(#[from] CurrentRoutinePreflightError),
    #[error("Manual Routine operation refused: {0:?}")]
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

/// A short historical lookup retains the original physical read source
/// while the catalogue provider answers. It grants no execution authority.
pub struct RoutineCatalogReadSource(CurrentRoutineReadSource);

impl RoutineCatalogReadSource {
    pub fn space_id(&self) -> Option<&str> {
        match &self.0.source.index_key {
            IndexKey::Root(_) => None,
            IndexKey::Space { space_id, .. } => Some(space_id),
        }
    }

    pub fn same_source(&self, other: &Self) -> bool {
        self.0.matches(&other.0)
    }
}

/// Exact read scope for keyed readback and history, including a retained
/// startup/recovery store without a current serving index.
struct CurrentRoutineReadSource {
    registration: Registration,
    lease: ProjectLease,
    source: ResolvedRoutineOwner,
    binding: RoutinePhysicalBootBinding,
    ordinary: bool,
}

impl CurrentRoutineReadSource {
    fn observe(
        gate: &StartupGate,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
    ) -> Result<Self, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let registration = gate
            .registration_for_recovery_claim(address)
            .map_err(|_| denied())?;
        let lease = gate.recovery_claim(&registration).ok_or_else(denied)?;
        let (source, binding) = resolve_registered_routine_source(
            &gate.host,
            &gate.owner,
            &lease,
            &address.project_id,
            address.machine_id,
            descriptor,
        )?;
        if source.project_path != registration.root
            || !binding.matches_project_key(&registration.physical)
        {
            return Err(denied());
        }
        // Current-work fences must not turn an ordinary store into a
        // startup recovery attempt.
        let ordinary = gate.inventory.lock().unwrap().clean.contains_key(address);
        Ok(Self {
            registration,
            lease,
            source,
            binding,
            ordinary,
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.registration == other.registration
            && self
                .lease
                .matches_generation(&other.lease.observe_generation())
            && self.source.index_key == other.source.index_key
            && self.source.space_path == other.source.space_path
            && self.binding == other.binding
            && self.ordinary == other.ordinary
    }

    async fn hold_store<'a>(
        &'a self,
        routines: &'a RoutineStoreState,
    ) -> Result<svode_core::routines::store_state::VerifiedDiscoveryStore<'a>, RoutineStoreError>
    {
        if self.ordinary {
            routines
                .hold_verified_discovery_store(&self.source.index_key, &self.source.space_path)
                .await
        } else {
            routines
                .hold_startup_discovery_store(&self.source.index_key, &self.source.space_path)
                .await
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

/// The original locked current selection's shared physical/catalogue/Git
/// identity. Neither the neutral observation nor these comparisons alone
/// grant action authority.
struct SelectedRoutineSource {
    address: ProjectAddress,
    source: CurrentSource,
    database: DatabaseIncarnation,
    candidate: RoutineDispatchCandidate,
    repository: PathBuf,
    access: RepositoryAccessSnapshot,
    catalog: RoutineCatalogSnapshot,
}

impl SelectedRoutineSource {
    fn from_ready(
        ready: CurrentRoutineReady,
        catalog: RoutineCatalogSnapshot,
    ) -> (Self, CurrentRoutineAction) {
        let CurrentRoutineReady {
            address,
            source,
            database,
            candidate,
            repository,
            access,
            action,
            ..
        } = ready;
        (
            Self {
                address,
                source,
                database,
                candidate,
                repository,
                access,
                catalog,
            },
            action,
        )
    }

    // The marked owner itself rechecks its native registered source,
    // claim, Work and DB while holding the namespace/store. Never acquire
    // the startup namespace or a neutral read hold recursively here.
    fn matches_current_definition(&self) -> bool {
        LocalOwner::physical_directory_key(&self.source.owner.owner_root)
            .is_ok_and(|physical| physical == self.source.owner_physical)
            && service::matches_dispatch_catalog(&self.source.owner, &self.catalog)
            && svode_core::git::access::local_repository_root(&self.source.owner.space_path)
                .is_ok_and(|root| root == self.repository)
    }

    fn matches_automatic_intent(
        &self,
        access: &RepositoryAccessState,
        intent: &AutomaticAdmission,
    ) -> bool {
        self.matches_current_definition()
            && access
                .routine_access_is_current(&self.repository, &self.access)
                .unwrap_or(false)
            && authority::read_key(&self.source.owner.space_path, &self.source.owner.identity())
                .unwrap_or(false)
            && match intent.coordination() {
                AutomaticCoordination::Schedule {
                    expected,
                    discarded,
                    ..
                } => intent.run().is_ok_and(|run| {
                    AutomaticCoordination::due_schedule(
                        run.definition,
                        run.definition_fingerprint,
                        expected,
                        chrono::Utc::now(),
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|(coordination, trigger)| {
                        trigger == run.admission.trigger
                            && matches!(coordination,
                            AutomaticCoordination::Schedule { discarded: current, .. }
                            if &current == discarded)
                    })
                }),
                AutomaticCoordination::Event { .. } => true,
            }
    }

    fn matches_source(
        &self,
        gate: &Arc<StartupGate>,
        lifecycle: &Lifecycle,
        descriptor: &RoutineOwnerDescriptor,
    ) -> Result<bool, CurrentRoutinePreflightError> {
        Ok(self
            .source
            .matches(&gate.current_source(lifecycle, &self.address, descriptor, None)?))
    }

    async fn revalidate<'a>(
        &self,
        gate: &Arc<StartupGate>,
        lifecycle: &Lifecycle,
        git: &'a GitRuntime,
        access: &RepositoryAccessState,
        descriptor: &RoutineOwnerDescriptor,
    ) -> Result<&'a GitCli, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        if !self.matches_source(gate, lifecycle, descriptor)? {
            return Err(denied());
        }
        let cli = git.cli().map_err(AppError::from)?;
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let target = RoutineMutationRuntime::new(git, access, &access_path, false);
        service::revalidate_owner(&target, &self.source.owner, &self.repository).await?;
        if resolve_repository(cli, &self.repository)
            .await
            .map_err(AppError::from)?
            != self.repository
        {
            return Err(denied());
        }
        let current_access = VersionWork::unscoped(authorize_mutation_snapshot(
            git,
            access,
            &access_path,
            &self.repository,
        ))
        .await?;
        if current_access != self.access || !self.matches_source(gate, lifecycle, descriptor)? {
            return Err(denied());
        }
        Ok(cli)
    }

    /// Both automatic actions reread the one selected coordination under
    /// the same verified store incarnation before accepting Work. Actual
    /// admission still compares it in the existing writer transaction.
    async fn recheck_automatic(
        &self,
        runtime: &ProjectRuntime,
        gate: &Arc<StartupGate>,
        lifecycle: &Lifecycle,
        access: &RepositoryAccessState,
        cli: &GitCli,
        descriptor: &RoutineOwnerDescriptor,
        intent: &AutomaticAdmission,
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<CurrentRoutineDispatch>, CurrentRoutinePreflightError> {
        let selected_repository = access
            .routine_repository_id(cli, &self.repository, &self.access)
            .await
            .map_err(AppError::from)?;
        if selected_repository.as_deref() != Some(intent.repository_id())
            || !self.matches_source(gate, lifecycle, descriptor)?
            || !still_current()
        {
            return Err(CurrentRoutinePreflightError::SourceUnavailable);
        }
        let store = runtime
            .routines()
            .hold_verified_discovery_store(
                &self.source.owner.index_key,
                &self.source.owner.space_path,
            )
            .await?;
        if store.incarnation() != self.database
            || !store.automatic_coordination_is_current(intent).await?
        {
            return Ok(Some(CurrentRoutineDispatch::blocked(
                RoutineDispatchBlockedCode::InvalidRoutine,
                "Automatic coordination or source changed",
            )));
        }
        drop(store);
        if !still_current() || !self.matches_source(gate, lifecycle, descriptor)? {
            return Err(CurrentRoutinePreflightError::SourceUnavailable);
        }
        Ok(None)
    }
}

/// Share the exact marked selection and scoped ACP start for manual and
/// automatic RunAgent without reselecting a candidate.
struct CurrentAcpSelection {
    common: SelectedRoutineSource,
    plan: Box<ReadyExecutor>,
}

struct CurrentScopeStartRefusal {
    record: Box<RoutineRunRecord>,
    refusal: LaunchRefused,
}

impl CurrentAcpSelection {
    fn from_ready(
        ready: CurrentRoutineReady,
        catalog: RoutineCatalogSnapshot,
    ) -> Result<Self, CurrentRoutinePreflightError> {
        let (common, action) = SelectedRoutineSource::from_ready(ready, catalog);
        let CurrentRoutineAction::RunAgent(plan) = action else {
            return Err(CurrentRoutinePreflightError::SourceUnavailable);
        };
        Ok(Self { common, plan })
    }

    fn matches_current_launch(&self, setup: &AgentSetupHost) -> bool {
        resolve_current_executor(
            setup,
            &self.common.source.owner,
            self.common.candidate.executor.as_deref(),
        ) == ExecutorResolution::Resolved(self.plan.executor.clone())
            && self
                .common
                .source
                .owner
                .space_path
                .canonicalize()
                .as_ref()
                .ok()
                == Some(&self.plan.launch.cwd)
    }

    fn matches_current_definition(&self, setup: &AgentSetupHost) -> bool {
        self.common.matches_current_definition() && self.matches_current_launch(setup)
    }

    async fn revalidate<'a>(
        &self,
        gate: &Arc<StartupGate>,
        lifecycle: &Lifecycle,
        git: &'a GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        descriptor: &RoutineOwnerDescriptor,
    ) -> Result<&'a GitCli, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        if !self.common.matches_source(gate, lifecycle, descriptor)? {
            return Err(denied());
        }
        let Readiness::Ready(mut current_ready) = executor_readiness(
            setup,
            &self.common.source.owner,
            self.common.candidate.executor.as_deref(),
            Default::default(),
        )
        .await
        else {
            return Err(denied());
        };
        let cwd = PathBuf::from(&current_ready.executor.launch_space_path)
            .canonicalize()
            .map_err(|_| denied())?;
        current_ready.launch.cwd.clone_from(&cwd);
        if cwd != self.common.source.owner.space_path
            || current_ready.executor != self.plan.executor
            || current_ready.launch != self.plan.launch
        {
            return Err(denied());
        }
        self.common
            .revalidate(gate, lifecycle, git, access, descriptor)
            .await
    }

    fn provisional_work(&self) -> Work {
        Work::AgentTurn {
            agent: self.plan.launch.agent.clone(),
            session: None,
            cwd: self.plan.launch.cwd.clone(),
        }
    }

    fn frozen_prompt(&self, launch_id: &str, event_context: Option<String>) -> String {
        AdapterRuntimeRegistry.acp_routine_prompt(&ManualRoutineLaunchInput {
            instruction: self.common.candidate.definition.body.clone(),
            launch_id: launch_id.into(),
            owner_kind: match self.common.source.owner.descriptor.kind {
                RoutineOwnerKind::Project => "project",
                RoutineOwnerKind::Space => "space",
                RoutineOwnerKind::Collection => "collection",
            }
            .into(),
            owner_path: self.common.source.owner.descriptor.owner_path.clone(),
            event_context,
        })
    }

    async fn start<'a>(
        self,
        host: CurrentAcpHost<'a>,
        agents: &AgentSessionHost,
        invalidate: &(dyn Fn(&ResolvedRoutineOwner) + Sync),
        record: RoutineRunRecord,
        scope: RoutineBootScope,
        work: WorkLease,
        prompt: String,
        origin: CurrentAcpOrigin<'a>,
    ) -> Result<Box<PreparedCurrentRoutineExecution<'a>>, CurrentScopeStartRefusal> {
        let gate = host.gate();
        let claim = &self.common.source.lease;
        let denied = || LaunchRefused {
            error: AgentRuntimeError::WriterRequired,
            left: None,
        };
        let rejected = || CurrentScopeStartRefusal {
            record: Box::new(record.clone()),
            refusal: denied(),
        };
        let accepted = gate
            .host
            .observe_accepted_agent_work(host.lifecycle, &gate.owner, &work, claim)
            .map_err(|_| rejected())?;
        let generation = uuid::Uuid::new_v4();
        let protection = host
            .lifecycle
            .protect_routine_work(
                &work,
                &self.common.address,
                &self.provisional_work(),
                claim,
                &self.common.source.owner.project_path,
                &scope,
                generation,
            )
            .filter(RoutineWorkProtection::release_with_work)
            .ok_or_else(rejected)?;
        // Other clients can now observe the reserved attempt before ACP binds a session.
        invalidate(&self.common.source.owner);
        let values = LaunchValues {
            portable: setting_values(&self.plan.executor.portable_settings),
            device: setting_values(&self.plan.executor.device_settings),
        };
        let launch = async {
            let recheck = async || {
                host.verify_selection(&self, &origin, &record)
                    .await
                    .map_err(|_| denied())?;
                gate.host
                    .validate_accepted_agent_work(host.lifecycle, &gate.owner, claim, &accepted)
                    .map_err(|_| denied())?;
                let source = &self.common.source.owner;
                let pool = host
                    .runtime
                    .routines()
                    .reopen_current_verified(&source.index_key, &source.space_path)
                    .await
                    .map_err(|_| denied())?;
                if read_run_by_id(&pool, &record.routine_run_id)
                    .await
                    .map_err(|_| denied())?
                    .as_ref()
                    != Some(&record)
                {
                    return Err(denied());
                }
                if let CurrentAcpOrigin::Automatic(action, repository) = &origin
                    && (!repository
                        .verify_current(action.candidate())
                        .await
                        .unwrap_or(false)
                        || !action.verify(&pool, &record).await.unwrap_or(false))
                {
                    return Err(denied());
                }
                if !host.selection_current(&self, &origin, &record) {
                    return Err(denied());
                }
                Ok(())
            };
            recheck().await?;
            let pending = begin_accepted_work_origin(&gate.host, &accepted)
                .await
                .map_err(|_| denied())?;
            recheck().await?;
            let result = agents
                .launch_session(
                    &scope.launch_id,
                    self.plan.launch.clone(),
                    &self.plan.launch.cwd,
                    &values,
                )
                .await;
            recheck().await?;
            let session = match &result {
                Ok((key, _)) => Some(key),
                Err(reason) => reason.left.as_ref(),
            };
            if let Some(key) = session {
                if key.agent != self.plan.launch.agent
                    || result.is_ok()
                        && !agents
                            .runtime()
                            .session_workdir(key)
                            .is_ok_and(|dir| accepted.matches_workdir(&dir))
                {
                    return Err(denied());
                }
                bind_session_origin(Some(pending), key)
                    .await
                    .map_err(|_| denied())?;
                if !matches_accepted_work_origin(&gate.host, &accepted, key).unwrap_or(false) {
                    return Err(denied());
                }
            }
            result
        }
        .await;
        match launch {
            Ok((session, connection)) => {
                let database = self.common.database;
                Ok(Box::new(PreparedCurrentRoutineExecution {
                    custody: Arc::new(tokio::sync::Mutex::new(CurrentRoutineExecutionCustody {
                        accepted,
                        version_work: None,
                        database,
                    })),
                    record,
                    prompt,
                    selected: self,
                    host,
                    origin,
                    work,
                    agents: agents.runtime().clone(),
                    connection,
                    session,
                    protection,
                    scope,
                    generation,
                    #[cfg(feature = "test-support")]
                    link_wait: None,
                }))
            }
            Err(refusal) => {
                let mut turn = OriginalTurn::new(&record, work, || {}).map_err(|_| rejected())?;
                let reason = crate::routine_execution::dispatch_preflight::launch_refusal(
                    &refusal.error,
                    self.plan.executor.source,
                    &self.plan.executor.agent,
                );
                turn.refused(refusal.left.clone(), reason)
                    .map_err(|_| rejected())?;
                let pending = PendingSettlement {
                    turn,
                    runtime: host.runtime.clone(),
                    claim: claim.clone(),
                    scope,
                    database: self.common.database,
                    protection,
                };
                let mut record = record;
                if pending.settle_refusal().await.is_ok()
                    && let Ok(store) = host
                        .runtime
                        .routines()
                        .hold_verified_discovery_store(
                            &self.common.source.owner.index_key,
                            &self.common.source.owner.space_path,
                        )
                        .await
                    && store.incarnation() == self.common.database
                    && let Ok(Some(settled)) = store.read_run(&record.routine_run_id).await
                {
                    record = settled;
                }
                invalidate(&self.common.source.owner);
                Err(CurrentScopeStartRefusal {
                    record: Box::new(record),
                    refusal,
                })
            }
        }
    }
}

/// Original current property selection consumed by its actual owner. It
/// stays with the original unconsumed action gate for the later actual
/// permit, not with the neutral caller or a second operation registry.
pub(crate) struct CurrentPropertySelection<'a> {
    common: SelectedRoutineSource,
    intent: AutomaticAdmission,
    mutation_paths: Vec<PathBuf>,
    access_owner: &'a RepositoryAccessState,
}

impl<'a> CurrentPropertySelection<'a> {
    pub(crate) fn intent(&self) -> &AutomaticAdmission {
        &self.intent
    }
    pub(crate) fn database(&self) -> DatabaseIncarnation {
        self.common.database
    }
    pub(crate) fn repository(&self) -> &Path {
        &self.common.repository
    }
    pub(crate) fn access_snapshot(&self) -> &RepositoryAccessSnapshot {
        &self.common.access
    }
    pub(crate) fn access_owner(&self) -> &'a RepositoryAccessState {
        self.access_owner
    }
    pub(crate) fn claim(&self) -> &ProjectLease {
        &self.common.source.lease
    }
    pub(crate) fn project(&self) -> &ProjectAddress {
        &self.common.address
    }
    pub(crate) fn space_id(&self) -> Option<&str> {
        let id = &self.common.source.owner.descriptor.space_id;
        (id != "root").then_some(id.as_str())
    }
    pub(crate) fn owner(&self) -> &ResolvedRoutineOwner {
        &self.common.source.owner
    }
    pub(crate) fn matches_mutation_paths(&self, paths: &[PathBuf]) -> bool {
        paths.iter().collect::<std::collections::BTreeSet<_>>()
            == self
                .mutation_paths
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
            && paths.iter().all(|path| {
                svode_core::git::access::local_repository_root(path)
                    .is_ok_and(|root| root == self.common.repository)
            })
    }
    pub(crate) fn matches_current_before_action(&self) -> bool {
        self.common
            .matches_automatic_intent(self.access_owner, &self.intent)
            && self.intent.selected_event().is_some_and(|event| {
                property_dispatch_paths(
                    &self.common.source.owner,
                    event,
                    &self.common.candidate.definition,
                )
                .as_ref()
                    == Some(&self.mutation_paths)
            })
            && self.mutation_paths.iter().all(|path| {
                svode_core::git::access::local_repository_root(path)
                    .is_ok_and(|root| root == self.common.repository)
            })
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

/// Candidates from one exact scheduler owner. They are not admission
/// tokens: the original protected dispatcher reselects the same pending
/// head or saved schedule under its own current-source locks.
async fn current_blocker(
    gate: &StartupGate,
    lifecycle: &Lifecycle,
    address: &ProjectAddress,
    owner: &ResolvedRoutineOwner,
    claim: &ProjectLease,
    store: &svode_core::routines::store_state::VerifiedDiscoveryStore<'_>,
    routine_id: &str,
    repository: Option<(&GitRuntime, &RepositoryAccessState, &Path)>,
) -> Result<Option<RoutineAdmissionBlocker>, CurrentRoutinePreflightError> {
    let read = || store.admission_blocker(&owner.descriptor.owner_path, routine_id);
    let mut blocker = read().await?;
    if matches!(
        blocker,
        Some(RoutineAdmissionBlocker::PendingAutomaticIntent)
    ) && let Some((git, access, path)) = repository
    {
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let cli = git.require_cli().map_err(AppError::from)?;
        let snapshot = authorize_mutation_snapshot(git, access, &access_path, path).await?;
        if let Some(repository) = PreparedRoutineRepository::observe(
            access,
            &cli,
            &owner.space_path,
            &access_path,
            &snapshot,
        )
        .await
        .map_err(AppError::from)?
            && repository.repository_path() == path
        {
            store
                .reconcile_pending_claim(&owner.descriptor, routine_id, &repository, |admission| {
                    let invalid =
                        || RoutineStoreError::General("Cannot verify automatic claim owner".into());
                    gate.owner
                        .physical_project_keys(
                            &gate.host,
                            claim,
                            &owner.project_path,
                            &owner.space_path,
                        )
                        .map_err(|_| invalid())?;
                    Ok(admission.project_id == address.project_id
                        && admission.runtime.machine_id == address.machine_id
                        && (admission.runtime.instance_id == gate.host.identity().instance_id
                            || !gate
                                .owner
                                .instance_alive(admission.runtime.instance_id)
                                .map_err(|_| invalid())?))
                })
                .await?;
            blocker = read().await?;
        }
    }
    if let Some(RoutineAdmissionBlocker::Nonterminal(run)) = &blocker {
        let (_, state) = crate::routine_execution::recovery::reconcile_held_run(
            &gate.host,
            &gate.owner,
            claim,
            store,
            owner,
            &run.routine_run_id,
            chrono::Utc::now(),
            |record| {
                if lifecycle.has_current_routine_work(address, record, claim) {
                    lifecycle
                        .routine_live_evidence()
                        .for_run(&record.routine_run_id)
                } else {
                    ExecutionEvidence::Unverified
                }
            },
        )
        .await?;
        if !state.reserved() {
            return Ok(read().await?);
        }
    }
    Ok(blocker)
}

pub struct CurrentSchedulerDispatches {
    pub event: Option<(QueuedRoutineEvent, RoutineAction)>,
    pub schedules: Vec<String>,
    pub invalidation: Option<svode_core::routines::model::RoutineInvalidationPayload>,
}

impl ProjectRuntime {
    /// Discover the same project/Space/Collection owners the embedded
    /// scheduler did, using the exact clean registered project and its
    /// shared ordinary stores. No watcher is acquired by this observation.
    pub async fn current_scheduler_owners(
        &self,
        lifecycle: &Lifecycle,
        address: &ProjectAddress,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<RoutineOwnerDescriptor>, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let root = RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Project,
            space_id: "root".into(),
            owner_path: ".".into(),
        };
        let source = gate.current_source(lifecycle, address, &root, None)?;
        lifecycle
            .check_automatic_project(address, service_approved)
            .map_err(CurrentRoutinePreflightError::Admission)?;
        let _project = self
            .lifecycle_gate(&source.owner.project_path)
            .lock_owned()
            .await;
        if !source.matches(&gate.current_source(lifecycle, address, &root, None)?) {
            return Err(denied());
        }
        let discovered =
            service::discover_project_owners(self.routines(), &source.owner.project_path)
                .await
                .map_err(AppError::from)?;
        lifecycle
            .check_automatic_project(address, service_approved)
            .map_err(CurrentRoutinePreflightError::Admission)?;
        if !source.matches(&gate.current_source(lifecycle, address, &root, None)?) {
            return Err(denied());
        }
        for excluded in discovered.excluded_spaces {
            tracing::debug!(space = %excluded.space_id, reason = %excluded.reason, "routine scheduler excludes Space");
        }
        Ok(discovered
            .owners
            .into_iter()
            .map(|owner| owner.descriptor)
            .collect())
    }

    /// Maintain only non-claim schedule transitions and invalid pending
    /// events. Both actual automatic action families still enter through
    /// the marked admission owner, which advances the original checkpoint
    /// or queue atomically with the accepted attempt.
    pub async fn check_current_scheduler_owner(
        &self,
        lifecycle: &Lifecycle,
        git: &GitRuntime,
        access: &RepositoryAccessState,
        setup: &AgentSetupHost,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<CurrentSchedulerDispatches, CurrentRoutinePreflightError> {
        use chrono::{SecondsFormat, Utc};
        use svode_core::routines::{
            dispatch::schedule_candidates,
            model::RoutineInvalidationPayload,
            operational::RoutineScheduleState,
            schedule::{self, SavedScheduleCheck},
        };
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let original = gate.current_source(lifecycle, address, descriptor, None)?;
        let _project = self
            .lifecycle_gate(&original.owner.project_path)
            .lock_owned()
            .await;
        let current_at =
            |held: Option<&HeldRoutineDiscovery<'_>>| -> Result<(), CurrentRoutinePreflightError> {
                lifecycle
                    .check_automatic_project(address, service_approved)
                    .map_err(CurrentRoutinePreflightError::Admission)?;
                let source = gate.current_source(lifecycle, address, descriptor, held)?;
                if !original.matches(&source) {
                    return Err(denied());
                }
                Ok(())
            };
        current_at(None)?;
        let _maintenance = lifecycle
            .admit_project_maintenance(address.clone(), "routine_scheduler_tick")
            .map_err(CurrentRoutinePreflightError::Admission)?;
        let owner = &original.owner;
        let repository = mutation_repository(git, owner).await?;
        let _repository = git.get_lock(&repository).await.lock_owned().await;
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let target = RoutineMutationRuntime::new(git, access, &access_path, false);
        let resolved = service::revalidate_owner(&target, owner, &repository).await?;
        if resolved.owner_root != owner.owner_root {
            return Err(denied());
        }
        current_at(None)?;
        let store = self
            .routines()
            .hold_verified_discovery_store(&owner.index_key, &owner.space_path)
            .await?;
        let catalog = service::discover_owner(owner)
            .await
            .map_err(AppError::from)?;
        let consent = || authority::read_key(&owner.space_path, &owner.identity()).unwrap_or(false);
        let recheck = |requires_consent: bool| -> Result<(), RoutineStoreError> {
            if current_at(None).is_err()
                || !service::matches_dispatch_catalog(owner, &catalog)
                || (requires_consent && !consent())
                || !svode_core::git::access::local_repository_root(&owner.owner_root)
                    .is_ok_and(|root| root == repository)
            {
                return Err(RoutineStoreError::General(
                    "scheduler source changed".into(),
                ));
            }
            store.recheck_incarnation()
        };
        let blocker = async |routine_id: &str| {
            recheck(false)?;
            let result = current_blocker(
                gate,
                lifecycle,
                address,
                owner,
                &original.lease,
                &store,
                routine_id,
                Some((git, access, &repository)),
            )
            .await?;
            recheck(false)?;
            Ok::<_, CurrentRoutinePreflightError>(result)
        };
        // A crash can leave an active event with no pending successor.
        // Reconcile it before looking for the next pending event.
        for routine in &catalog.routines {
            if let Some(id) = &routine.routine_id {
                let _ = blocker(id).await?;
            }
        }
        let mut plan = CurrentSchedulerDispatches {
            event: None,
            schedules: Vec::new(),
            invalidation: None,
        };
        if consent()
            && let Some(event) = store
                .next_pending_automatic_event(&descriptor.owner_path)
                .await?
            && blocker(&event.routine_id).await?.is_none()
        {
            let selection = select_dispatch_candidate(
                &catalog,
                &RoutineDispatchRequest::Event {
                    routine_id: &event.routine_id,
                    definition_fingerprint: &event.definition_fingerprint,
                },
            );
            match selection {
                RoutineDispatchSelection::Ready(candidate) => {
                    if matches!(
                        &candidate.definition.action,
                        RoutineAction::UpdateProperties { .. }
                    ) && property_dispatch_paths(owner, &event, &candidate.definition).is_none()
                    {
                        if store
                            .retire_invalid_scheduler_event(&event, || recheck(true))
                            .await?
                        {
                            plan.invalidation = Some(RoutineInvalidationPayload::from_owner(owner));
                        }
                    } else {
                        plan.event = Some((event, candidate.definition.action.clone()));
                    }
                }
                RoutineDispatchSelection::Blocked { .. } => {
                    if store
                        .retire_invalid_scheduler_event(&event, || recheck(true))
                        .await?
                    {
                        plan.invalidation = Some(RoutineInvalidationPayload::from_owner(owner));
                    }
                }
            }
        }

        let now = Utc::now();
        for candidate in schedule_candidates(&catalog) {
            let routine_id = &candidate.routine_id;
            let expected = store
                .automatic_schedule_state(&descriptor.owner_path, routine_id)
                .await?;
            let check = match schedule::check_saved(
                &candidate.cron,
                &candidate.time_basis,
                candidate.missed_runs,
                &candidate.execution_fingerprint,
                expected.as_ref(),
                now,
            ) {
                Ok(check) => check,
                Err(error) => {
                    tracing::warn!(routine_id, %error, "routine schedule failed closed");
                    continue;
                }
            };
            let active = match blocker(routine_id).await? {
                None => None,
                Some(RoutineAdmissionBlocker::Nonterminal(row))
                    if row.has_live_writer(&lifecycle.routine_live_evidence()) =>
                {
                    Some(row)
                }
                _ => continue,
            };
            let mut skip_authority = None;
            let mut confirmed_skip = None;
            let (checkpoint, next_at, requires_consent) = match check {
                SavedScheduleCheck::Baseline { next_at } => (
                    now.to_rfc3339_opts(SecondsFormat::Secs, true),
                    next_at,
                    false,
                ),
                SavedScheduleCheck::Existing { evaluation } if !evaluation.had_occurrence => (
                    expected
                        .as_ref()
                        .expect("evaluated saved state")
                        .checkpoint_at
                        .clone(),
                    evaluation.next_at,
                    false,
                ),
                SavedScheduleCheck::Existing { evaluation } => {
                    if !consent() {
                        continue;
                    }
                    if active.is_some() {
                        confirmed_skip = evaluation.overlap_skip(
                            active
                                .as_ref()
                                .and_then(|row| row.admission.as_ref())
                                .map(|admission| &admission.trigger),
                        );
                        (
                            now.to_rfc3339_opts(SecondsFormat::Secs, true),
                            evaluation.next_at,
                            true,
                        )
                    } else if evaluation.due.is_some() {
                        // Admission checks exact readiness and access before
                        // committing its claim/checkpoint; never advance it here.
                        plan.schedules.push(routine_id.clone());
                        continue;
                    } else {
                        let RoutineAction::RunAgent { executor } = &candidate.definition.action
                        else {
                            continue;
                        };
                        let Readiness::Ready(ready) =
                            executor_readiness(setup, owner, Some(executor), Default::default())
                                .await
                        else {
                            continue;
                        };
                        let Ok(authorized) = VersionWork::unscoped(authorize_mutation_snapshot(
                            git,
                            access,
                            &access_path,
                            &repository,
                        ))
                        .await
                        else {
                            continue;
                        };
                        skip_authority = Some((executor, ready.executor, authorized));
                        confirmed_skip = evaluation.latest_policy_skip;
                        (
                            now.to_rfc3339_opts(SecondsFormat::Secs, true),
                            evaluation.next_at,
                            true,
                        )
                    }
                }
            };
            let next = RoutineScheduleState {
                definition_fingerprint: candidate.execution_fingerprint,
                checkpoint_at: checkpoint,
                next_run_at: next_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            };
            if expected.as_ref() == Some(&next) {
                continue;
            }
            if store
                .compare_scheduler_schedule(
                    &descriptor.owner_path,
                    routine_id,
                    expected.as_ref(),
                    &next,
                    active.as_deref(),
                    confirmed_skip.as_ref(),
                    || {
                        recheck(requires_consent)?;
                        if let Some((executor, resolved, authorized)) = &skip_authority
                            && (resolve_current_executor(setup, owner, Some(executor))
                                != ExecutorResolution::Resolved(resolved.clone())
                                || !access
                                    .routine_access_is_current(&repository, authorized)
                                    .unwrap_or(false))
                        {
                            return Err(RoutineStoreError::General(
                                "scheduler skip authority changed".into(),
                            ));
                        }
                        if active.as_ref().is_some_and(|row| {
                            !lifecycle.has_current_routine_work(address, row, &original.lease)
                        }) {
                            return Err(RoutineStoreError::General(
                                "scheduler's observed active run changed".into(),
                            ));
                        }
                        Ok(())
                    },
                )
                .await?
            {
                plan.invalidation = Some(RoutineInvalidationPayload::from_owner(owner));
            }
        }
        Ok(plan)
    }
}

impl ProjectRuntime {
    /// Read the original durable manual key on an actually accepted local
    /// Interface connection. An old instance key is a history lookup, not
    /// authority to launch in this instance. Never fall back between the
    /// ordinary and the recovery-only store or take a project claim here.
    pub async fn read_current_manual_run_by_key(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        operation: OperationKey,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
    ) -> Result<Option<RoutineRunRecord>, CurrentManualDispatchError> {
        Ok(
            match self
                .lookup_current_manual_key(
                    lifecycle,
                    caller,
                    operation,
                    address,
                    descriptor,
                    Some(routine_id),
                )
                .await?
            {
                ScopedManualKeyRead::Existing(record) => Some(*record),
                ScopedManualKeyRead::Absent | ScopedManualKeyRead::Mismatch => None,
            },
        )
    }

    /// Durable R2 Outcome uses its original outer typed Space target and
    /// key. The existing verified-store boundary is the sole reader.
    pub async fn read_scoped_manual_outcome_by_key(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        operation: OperationKey,
        target: &RequestAddress,
    ) -> Result<Option<RoutineRunRecord>, CurrentManualDispatchError> {
        let RequestAddress::Space { project, space_id } = target else {
            return Err(CurrentRoutinePreflightError::SourceUnavailable.into());
        };
        let descriptor = RoutineOwnerDescriptor {
            kind: if space_id.is_some() {
                RoutineOwnerKind::Space
            } else {
                RoutineOwnerKind::Project
            },
            space_id: space_id.clone().unwrap_or_else(|| "root".to_owned()),
            owner_path: ".".to_owned(),
        };
        match self
            .lookup_current_manual_key(lifecycle, caller, operation, project, &descriptor, None)
            .await?
        {
            ScopedManualKeyRead::Existing(record) => Ok(Some(*record)),
            ScopedManualKeyRead::Absent | ScopedManualKeyRead::Mismatch => Ok(None),
        }
    }

    // The dispatch path must distinguish a present mismatching row from
    // absence, while ordinary result lookup still returns no foreign row.
    async fn lookup_current_manual_key(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        operation: OperationKey,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: Option<&str>,
    ) -> Result<ScopedManualKeyRead, CurrentManualDispatchError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(denied)?;
        if !caller.is_current_local_interface(&gate.host) {
            return Err(CurrentManualDispatchError::CallerUnavailable);
        }
        if operation.instance_id.is_nil() || operation.key.is_nil() {
            return Err(CurrentManualDispatchError::InvalidOperationKey);
        }
        let observe = || {
            if !caller.is_current_local_interface(&gate.host) {
                return Err(CurrentManualDispatchError::CallerUnavailable);
            }
            Ok(CurrentRoutineReadSource::observe(
                gate, address, descriptor,
            )?)
        };
        let original = observe()?;
        let recheck = || -> Result<(), CurrentManualDispatchError> {
            if !original.matches(&observe()?) {
                return Err(denied().into());
            }
            Ok(())
        };
        let source = &original.source;
        let dormant =
            original.ordinary && !self.index().is_project_open(&source.project_path).await;
        let store = if dormant {
            self.routines()
                .hold_dormant_discovery_store(&source.index_key, &source.space_path)
                .await
        } else {
            original.hold_store(self.routines()).await
        }
        .map_err(CurrentRoutinePreflightError::from)?;
        recheck()?;
        let runtime = RoutineExecutionOwner {
            machine_id: address.machine_id,
            instance_id: operation.instance_id,
        };
        let record = match routine_id {
            Some(routine_id) => {
                store
                    .read_scoped_manual_run_by_key(
                        descriptor,
                        routine_id,
                        operation.key,
                        &address.project_id,
                        runtime,
                        caller.identity(),
                        manual_projection(caller),
                        &original.binding,
                    )
                    .await
            }
            None => {
                store
                    .read_scoped_manual_outcome_by_key(
                        descriptor,
                        operation.key,
                        &address.project_id,
                        runtime,
                        caller.identity(),
                        manual_projection(caller),
                        &original.binding,
                    )
                    .await
            }
        }
        .map_err(CurrentRoutinePreflightError::from)?;
        recheck()?;
        store
            .recheck_incarnation()
            .map_err(CurrentRoutinePreflightError::from)?;
        if original.ordinary
            && !dormant
            && let ScopedManualKeyRead::Existing(row) = &record
            && row.terminal_status.is_none()
            && let Some(admission) = &row.admission
            && admission.runtime.instance_id != gate.host.identity().instance_id
        {
            drop(store);
            let resolved = CurrentRoutineReadSource::observe(gate, address, &admission.owner)?;
            let (row, _) = crate::routine_execution::recovery::reconcile_run(
                &gate.host,
                &gate.owner,
                &resolved.lease,
                self.routines(),
                &resolved.source,
                &row.routine_run_id,
                chrono::Utc::now(),
                |_| ExecutionEvidence::Unverified,
            )
            .await
            .map_err(CurrentRoutinePreflightError::from)?;
            recheck()?;
            return Ok(ScopedManualKeyRead::Existing(Box::new(row)));
        }
        Ok(record)
    }

    /// Stop the exact accepted Routine Work, not a session found later by
    /// its native id. Terminal or unknown runs never cancel replacement work.
    pub async fn stop_current_routine_run(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        address: &ProjectAddress,
        routine_run_id: &str,
    ) -> Result<(), RuntimeError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .filter(|gate| caller.is_current_local_interface(&gate.host))
            .ok_or(RuntimeError::AddressDenied)?;
        if address.machine_id != gate.host.identity().machine.id {
            return Err(RuntimeError::AddressDenied);
        }
        let mut matches = lifecycle
            .accepted_routine_prompts()
            .into_iter()
            .filter(|producer| {
                producer.scope().project_id == address.project_id
                    && producer.scope().routine_run_id == routine_run_id
            });
        let producer = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or(RuntimeError::AddressDenied)?;
        let (custody, claim) = lifecycle
            .current_routine_custody(&producer)
            .ok_or(RuntimeError::AddressDenied)?;
        let custody = custody.lock().await;
        if !caller.is_current_local_interface(&gate.host) {
            return Err(RuntimeError::ProjectionDenied);
        }
        custody
            .validate(&producer, gate, &claim, self)
            .await
            .map_err(|_| RuntimeError::AddressDenied)?;
        producer
            .cancel_original()
            .then_some(())
            .ok_or(RuntimeError::AddressDenied)
    }

    /// Read an already linked run from its exact admitted physical source.
    pub async fn read_current_routine_catalog_run(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        run_id: &str,
    ) -> Result<Option<(RoutineRunRecord, RoutineCatalogReadSource)>, CurrentRoutinePreflightError>
    {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(denied)?;
        if !caller.is_current_local_interface(&gate.host) {
            return Err(denied());
        }
        let source = CurrentRoutineReadSource::observe(gate, address, descriptor)?;
        let store = source.hold_store(self.routines()).await?;
        let run = store.read_run(run_id).await?;
        if !source.matches(&CurrentRoutineReadSource::observe(
            gate, address, descriptor,
        )?) {
            return Err(denied());
        }
        drop(store);
        Ok(run.map(|run| (run, RoutineCatalogReadSource(source))))
    }

    /// Read one exact machine-owned Routine history. Existing retained
    /// recovery and ordinary sources share their verified database hold.
    /// No source or definition is created, opened as a writer, or restored.
    pub async fn read_current_routine_history(
        &self,
        lifecycle: &Lifecycle,
        caller: &Connection,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
        cursor: Option<&RoutineHistoryCursor>,
        limit: u32,
    ) -> Result<RoutineHistoryPage, CurrentRoutinePreflightError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(denied)?;
        let observe = || {
            if !caller.is_current_local_interface(&gate.host) {
                return Err(denied());
            }
            CurrentRoutineReadSource::observe(gate, address, descriptor)
        };
        let original = observe()?;
        let recheck = || {
            if !original.matches(&observe()?) {
                return Err(denied());
            }
            Ok(())
        };
        let store = original.hold_store(self.routines()).await?;
        recheck()?;
        if original.ordinary {
            current_blocker(
                gate,
                lifecycle,
                address,
                &original.source,
                &original.lease,
                &store,
                routine_id,
                None,
            )
            .await?;
        }
        let live = lifecycle.routine_live_evidence();
        let page = store
            .read_history(
                RoutineHistorySource {
                    machine_id: address.machine_id,
                    project_id: address.project_id.clone(),
                    owner: descriptor.clone(),
                    routine_id: routine_id.to_owned(),
                },
                cursor,
                limit,
                |record| live.for_run(&record.routine_run_id),
            )
            .await?;
        recheck()?;
        store.recheck_incarnation()?;
        Ok(page)
    }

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
    pub async fn prepare_current_manual_dispatch<'a>(
        self: &'a Arc<Self>,
        lifecycle: &'a Lifecycle,
        git_service: &'a Arc<GitService>,
        access: &'a RepositoryAccessState,
        setup: &'a AgentSetupHost,
        agents: &AgentSessionHost,
        invalidate: &(dyn Fn(&ResolvedRoutineOwner) + Sync),
        caller: &Connection,
        operation: OperationKey,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: Option<&str>,
        confirmed_previous_run_id: Option<&str>,
    ) -> Result<PreparedCurrentManualDispatch<'a>, CurrentManualDispatchError> {
        Box::pin(self.prepare_current_manual_dispatch_inner(
            lifecycle,
            git_service,
            access,
            setup,
            agents,
            invalidate,
            ManualDispatchCaller::LocalInterface { caller, operation },
            address,
            descriptor,
            routine_id,
            expected_fingerprint,
            confirmed_previous_run_id,
        ))
        .await
    }

    /// Prepared local Agent manual dispatch over the single protected manual
    /// Routine dispatcher. Requires an already admitted local MCP request on a
    /// clean, registered, served project and never admits a Routine-launched
    /// caller or unregistered short session.
    pub async fn prepare_current_agent_manual_dispatch<'a>(
        self: &'a Arc<Self>,
        lifecycle: &'a Lifecycle,
        git_service: &'a Arc<GitService>,
        access: &'a RepositoryAccessState,
        setup: &'a AgentSetupHost,
        agents: &AgentSessionHost,
        invalidate: &(dyn Fn(&ResolvedRoutineOwner) + Sync),
        request: &crate::project_sessions::AdmittedLocalMcpRequest,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: &str,
    ) -> Result<PreparedCurrentManualDispatch<'a>, CurrentManualDispatchError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(denied)?;
        if request
            .managed_origin()
            .is_some_and(|(origin, _)| origin.routine().is_some())
        {
            return Err(CurrentManualDispatchError::CallerUnavailable);
        }
        if !request.uses_served_index() {
            return Err(denied().into());
        }
        self.recheck_admitted_managed_invocation(lifecycle, request)
            .await
            .map_err(agent_manual_recheck_error)?;
        let address = request
            .prepared()
            .claim()
            .registered_address()
            .map_err(|_| denied())?
            .ok_or_else(denied)?;
        let admitted_space = request.requested_keys().into_iter().any(|key| {
            request
                .current_requested_source(&key)
                .is_ok_and(|(physical, _)| {
                    physical.project() == request.owner_project()
                        && svode_core::index::state::IndexRuntimeState::space_id_for_key(&physical)
                            .as_deref()
                            .unwrap_or("root")
                            == descriptor.space_id
                })
        });
        if !admitted_space {
            return Err(denied().into());
        }
        let operation = OperationKey {
            instance_id: gate.host.identity().instance_id,
            key: uuid::Uuid::new_v4(),
        };
        Box::pin(self.prepare_current_manual_dispatch_inner(
            lifecycle,
            git_service,
            access,
            setup,
            agents,
            invalidate,
            ManualDispatchCaller::AdmittedLocalAgent { request, operation },
            &address,
            descriptor,
            routine_id,
            Some(expected_fingerprint),
            None,
        ))
        .await
    }

    async fn prepare_current_manual_dispatch_inner<'a>(
        self: &'a Arc<Self>,
        lifecycle: &'a Lifecycle,
        git_service: &'a Arc<GitService>,
        access: &'a RepositoryAccessState,
        setup: &'a AgentSetupHost,
        agents: &AgentSessionHost,
        invalidate: &(dyn Fn(&ResolvedRoutineOwner) + Sync),
        caller: ManualDispatchCaller<'_>,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: Option<&str>,
        confirmed_previous_run_id: Option<&str>,
    ) -> Result<PreparedCurrentManualDispatch<'a>, CurrentManualDispatchError> {
        let git = git_service.runtime().as_ref();
        let host = CurrentAcpHost {
            runtime: self,
            lifecycle,
            git: git_service,
            access,
            setup,
        };
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(denied)?;
        caller.verify_async_current(self, lifecycle, gate).await?;
        let operation = caller.operation();
        if operation.instance_id.is_nil() || operation.key.is_nil() {
            return Err(CurrentManualDispatchError::InvalidOperationKey);
        }
        let caller_identity = caller.identity(gate);
        let request = RoutineManualRequest {
            confirmed_previous_run_id: confirmed_previous_run_id.map(str::to_owned),
            projection: caller.projection(),
            expected_fingerprint: expected_fingerprint.map(str::to_owned),
        };
        let lookup = async || match caller {
            ManualDispatchCaller::LocalInterface {
                caller: connection,
                operation,
            } => match self
                .lookup_current_manual_key(
                    lifecycle,
                    connection,
                    operation,
                    address,
                    descriptor,
                    Some(routine_id),
                )
                .await?
            {
                ScopedManualKeyRead::Existing(record)
                    if record
                        .admission
                        .as_ref()
                        .and_then(|admission| admission.manual_request.as_ref())
                        == Some(&request) =>
                {
                    Ok(Some(record))
                }
                ScopedManualKeyRead::Absent => Ok(None),
                ScopedManualKeyRead::Existing(_) | ScopedManualKeyRead::Mismatch => Err(
                    CurrentManualDispatchError::Work(RuntimeError::OperationKeyMismatch),
                ),
            },
            ManualDispatchCaller::AdmittedLocalAgent { .. } => Ok(None),
        };
        if let Some(record) = lookup().await? {
            return Ok(PreparedCurrentManualDispatch::Existing(record));
        }
        // A prior instance key is history only. Even actual absence in
        // today's store cannot authorize repeating it.
        if operation.instance_id != gate.host.identity().instance_id {
            return Err(CurrentManualDispatchError::InvalidOperationKey);
        }
        let manual_operation = CurrentManualOperation {
            key: operation,
            participant: caller_identity.participant_id,
            project: address.clone(),
            owner: descriptor.clone(),
            routine_id: routine_id.to_owned(),
            request: request.clone(),
        };
        if let Err(error) = lifecycle.check_current_manual_operation(&manual_operation) {
            if let Some(record) = lookup().await? {
                return Ok(PreparedCurrentManualDispatch::Existing(record));
            }
            return Err(CurrentManualDispatchError::Work(error));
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
        .await;
        caller.verify_async_current(self, lifecycle, gate).await?;
        // A concurrent first request may have accepted its row while we
        // waited for the actual project/repository guards. If ready, both
        // original guards are still held. A neutral refusal is not an
        // authoritative answer about this original key either.
        if let Some(record) = lookup().await? {
            return Ok(PreparedCurrentManualDispatch::Existing(record));
        }
        if let Err(error) = lifecycle.check_current_manual_operation(&manual_operation) {
            if let Some(record) = lookup().await? {
                return Ok(PreparedCurrentManualDispatch::Existing(record));
            }
            return Err(CurrentManualDispatchError::Work(error));
        }
        let locked = match locked? {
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
        let selected = CurrentAcpSelection::from_ready(*ready, catalog)?;
        // Keep the original project and repository guards through the
        // existing marked admission, not a new neutral read hold.
        let cli =
            Box::pin(selected.revalidate(gate, lifecycle, git, access, setup, descriptor)).await?;
        let physical =
            PhysicalRoutineRepository::observe(cli, &selected.common.source.owner.space_path)
                .await
                .map_err(AppError::from)
                .map_err(CurrentRoutinePreflightError::from)?;
        if physical.root() != selected.common.repository {
            return Err(denied().into());
        }
        caller.verify_async_current(self, lifecycle, gate).await?;
        let still_current = || {
            caller.is_sync_current(lifecycle, gate) && selected.matches_current_definition(setup)
        };
        if !still_current() {
            return Err(denied().into());
        }
        let runtime = RoutineExecutionOwner {
            machine_id: selected.common.address.machine_id,
            instance_id: gate.host.identity().instance_id,
        };
        let scope = RoutineBootScope {
            project_id: selected.common.address.project_id.clone(),
            owner: selected.common.source.owner.descriptor.clone(),
            runtime,
            routine_id: selected.common.candidate.routine_id.clone(),
            routine_run_id: ulid::Ulid::new().to_string().to_ascii_lowercase(),
            launch_id: ulid::Ulid::new().to_string().to_ascii_lowercase(),
        };
        let admission = RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            runtime,
            executor: RoutineExecutionAgent::Agent {
                actor_id: selected.plan.executor.actor_reference.clone(),
                agent: Some(selected.plan.launch.agent.clone()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: caller_identity,
            },
            manual_request: Some(request.clone()),
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };

        // This single Work is provisional until the existing scoped start
        // can bind it to the real session. No second Work/Git owner or
        // earlier neutral observation grants the execution.
        let work = match lifecycle
            .admit_current_manual_work(selected.provisional_work(), manual_operation)
        {
            Ok(work) => work,
            Err(
                error
                @ (RuntimeError::OperationOutcomeUnknown | RuntimeError::OperationKeyMismatch),
            ) => {
                if let Some(record) = lookup().await? {
                    return Ok(PreparedCurrentManualDispatch::Existing(record));
                }
                return Err(CurrentManualDispatchError::Work(error));
            }
            Err(error) => return Err(CurrentManualDispatchError::Work(error)),
        };
        let store = self
            .routines()
            .hold_verified_discovery_store(
                &selected.common.source.owner.index_key,
                &selected.common.source.owner.space_path,
            )
            .await
            .map_err(CurrentRoutinePreflightError::from)?;
        if store.incarnation() != selected.common.database {
            return Err(denied().into());
        }
        let result = store
            .admit_current_manual(
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: &selected.common.candidate.execution_fingerprint,
                    definition: &selected.common.candidate.definition,
                    admission: &admission,
                    operation_key: Some(operation.key),
                    launch_id: Some(&scope.launch_id),
                    accepted_at: chrono::Utc::now(),
                },
                || {
                    still_current()
                        && selected
                            .common
                            .matches_source(gate, lifecycle, descriptor)
                            .unwrap_or(false)
                        && access
                            .routine_access_is_current(
                                &selected.common.repository,
                                &selected.common.access,
                            )
                            .unwrap_or(false)
                },
            )
            .await
            .map_err(CurrentRoutinePreflightError::from)?;
        drop(store);
        let admitted = match result {
            RoutineRunAdmitResult::Admitted(record) => record,
            RoutineRunAdmitResult::Existing(_) => {
                return lookup()
                    .await?
                    .map(PreparedCurrentManualDispatch::Existing)
                    .ok_or(CurrentManualDispatchError::Work(
                        RuntimeError::OperationOutcomeUnknown,
                    ));
            }
            refusal => {
                return Ok(PreparedCurrentManualDispatch::Refused {
                    refusal: CurrentManualAdmissionRefusal::Ordinary(Box::new(refusal)),
                    never_started_cleared: true,
                });
            }
        };

        // Only the committed original admission transfers the authenticated
        // caller value into the one-use execution. Before admission the live
        // native stream was mandatory; after admission its loss alone cannot
        // cancel this Work. The remaining start/prompt checks still bind the
        // original caller and request to the current source and admitted row.
        // Release the selection guards during ACP initialization.
        drop(repo_guard);
        drop(project_guard);
        let prompt = selected.frozen_prompt(&scope.launch_id, None);
        match Box::pin(selected.start(
            host,
            agents,
            invalidate,
            admitted,
            scope,
            work,
            prompt,
            CurrentAcpOrigin::Manual {
                caller: caller_identity,
                operation,
                request,
                physical,
            },
        ))
        .await
        {
            Ok(execution) => Ok(PreparedCurrentManualDispatch::ScopePrepared(execution)),
            Err(CurrentScopeStartRefusal { record, refusal }) => {
                Ok(PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal })
            }
        }
    }

    /// Actual elected automatic ACP dispatch. The only input is a current
    /// schedule/event identifier. Consume the same private locked selector
    /// rather than accepting a previously observed neutral intent.
    pub async fn prepare_current_automatic_acp_dispatch<'a>(
        self: &'a Arc<Self>,
        lifecycle: &'a Lifecycle,
        git_service: &'a Arc<GitService>,
        access: &'a RepositoryAccessState,
        setup: &'a AgentSetupHost,
        agents: &AgentSessionHost,
        invalidate: &(dyn Fn(&ResolvedRoutineOwner) + Sync),
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        request: CurrentAutomaticRoutineRequest<'_>,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedCurrentAutomaticAcpDispatch<'a>, CurrentAutomaticDispatchError> {
        let git = git_service.runtime().as_ref();
        let host = CurrentAcpHost {
            runtime: self,
            lifecycle,
            git: git_service,
            access,
            setup,
        };
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let locked = Box::pin(self.select_current_routine(
            lifecycle,
            git,
            access,
            setup,
            address,
            descriptor,
            CurrentSelectionRequest::Automatic(request),
        ))
        .await?;
        let locked = match locked {
            LockedCurrentRoutineDispatch::Ready(locked) => locked,
            LockedCurrentRoutineDispatch::NotReady(result) => {
                return Ok(PreparedCurrentAutomaticAcpDispatch::NotReady(result));
            }
        };
        let LockedCurrentRoutineReady {
            ready,
            catalog,
            automatic,
            project: project_guard,
            repository: repo_guard,
        } = *locked;
        if !matches!(&ready.action, CurrentRoutineAction::RunAgent(_)) {
            return Ok(PreparedCurrentAutomaticAcpDispatch::NotReady(
                CurrentRoutineDispatch::blocked(
                    RoutineDispatchBlockedCode::UnsupportedAction,
                    "Automatic ACP dispatch requires run_agent",
                ),
            ));
        }
        let automatic = automatic.ok_or_else(denied)?;
        let intent = &automatic.admission;
        let selected = CurrentAcpSelection::from_ready(*ready, catalog)?;
        let cli =
            Box::pin(selected.revalidate(gate, lifecycle, git, access, setup, descriptor)).await?;
        let run = intent.run().map_err(CurrentRoutinePreflightError::from)?;
        let scope = RoutineBootScope {
            project_id: run.admission.project_id.clone(),
            owner: run.admission.owner.clone(),
            runtime: run.admission.runtime,
            routine_id: run.routine_id.into(),
            routine_run_id: run.routine_run_id.into(),
            launch_id: run.launch_id.ok_or_else(denied)?.into(),
        };
        let event_context = intent
            .selected_event()
            .map(|event| -> Result<String, RoutineStoreError> {
                let payload: CollectionEventPayload = serde_json::from_str(&event.payload_json)
                    .map_err(|error| RoutineStoreError::General(error.to_string()))?;
                // Preserve the existing Routine prompt's original pending
                // payload; activation binds the run id in the durable queue.
                serde_json::to_string(&payload)
                    .map_err(|error| RoutineStoreError::General(error.to_string()))
            })
            .transpose()
            .map_err(CurrentRoutinePreflightError::from)?;
        let prompt = selected.frozen_prompt(&scope.launch_id, event_context);
        let still_current = || {
            selected.common.matches_automatic_intent(access, intent)
                && selected.matches_current_launch(setup)
        };
        if let Some(result) = Box::pin(selected.common.recheck_automatic(
            self,
            gate,
            lifecycle,
            access,
            cli,
            descriptor,
            intent,
            &still_current,
        ))
        .await?
        {
            return Ok(PreparedCurrentAutomaticAcpDispatch::NotReady(result));
        }
        // This is the single provisional AgentTurn Work and original
        // retained claim. No manual operation key or second executor.
        let work = lifecycle
            .admit_current_automatic_work(
                selected.provisional_work(),
                &selected.common.address,
                intent,
                service_approved,
            )
            .map_err(CurrentAutomaticDispatchError::Work)?;
        let source = &selected.common.source.owner;
        let remote = selected.common.access.status == RepositoryAccessStatus::Writable;
        let access_path = gate.host.config_dir().join(ACCESS_STORE_FILE);
        let repository = match selected.common.access.status {
            RepositoryAccessStatus::Local => {
                PreparedRoutineRepository::observe_local(
                    access,
                    cli,
                    &source.space_path,
                    &access_path,
                    &selected.common.access,
                )
                .await
            }
            RepositoryAccessStatus::Writable => {
                PreparedRoutineRepository::prepare_fresh_remote_claim(
                    access,
                    cli,
                    &source.project_path,
                    &source.space_path,
                    &access_path,
                    &selected.common.access,
                    Some((&selected.common.repository, intent.repository_id())),
                    // The repository validates its own snapshot under the
                    // publication lock. Re-entering access here would deadlock.
                    || {
                        selected
                            .common
                            .matches_source(gate, lifecycle, descriptor)
                            .unwrap_or(false)
                            && selected.matches_current_launch(setup)
                            && selected.common.matches_current_definition()
                            && authority::read_key(&source.space_path, &source.identity())
                                .unwrap_or(false)
                    },
                )
                .await
            }
            _ => return Err(denied().into()),
        }
        .map_err(AppError::from)
        .map_err(CurrentRoutinePreflightError::from)?
        .filter(|r| r.repository_path() == selected.common.repository)
        .ok_or_else(denied)?;
        let store = self
            .routines()
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await
            .map_err(CurrentRoutinePreflightError::from)?;
        if store.incarnation() != selected.common.database {
            return Err(denied().into());
        }
        let result = Box::pin(
            store.admit_current_automatic(intent, &repository, remote, || {
                still_current()
                    && selected
                        .common
                        .matches_source(gate, lifecycle, descriptor)
                        .unwrap_or(false)
            }),
        )
        .await
        .map_err(CurrentRoutinePreflightError::from)?;
        drop(store);
        let remote_refusal = |refusal| PreparedCurrentAutomaticAcpDispatch::RemoteRefused {
            refusal,
            never_started_cleared: true,
        };
        let action = match result {
            CurrentAutomaticResult::Admitted(action) => action,
            CurrentAutomaticResult::Local(result) => {
                return Ok(PreparedCurrentAutomaticAcpDispatch::LocalRefused {
                    refusal: CurrentLocalAutomaticRefusal::Ordinary(result),
                    never_started_cleared: true,
                });
            }
            CurrentAutomaticResult::Remote(reason) => {
                return Ok(remote_refusal(PreparedRemoteRefusal::Prepare(reason)));
            }
            CurrentAutomaticResult::Lost => {
                return Ok(remote_refusal(PreparedRemoteRefusal::ResolvedLoss));
            }
            CurrentAutomaticResult::Unresolved(reason) => {
                return Ok(remote_refusal(PreparedRemoteRefusal::Unresolved(reason)));
            }
        };
        let admitted = action.record().clone();
        let origin = CurrentAcpOrigin::Automatic(action, Box::new(repository));
        // Only the positively admitted and permitted attempt starts;
        // no neutral lock, prompt, Git turn or public Launched here.
        drop(repo_guard);
        drop(project_guard);
        match Box::pin(selected.start(
            host, agents, invalidate, admitted, scope, work, prompt, origin,
        ))
        .await
        {
            Ok(execution) => Ok(PreparedCurrentAutomaticAcpDispatch::ScopePrepared(
                execution,
            )),
            Err(CurrentScopeStartRefusal { record, refusal }) => {
                Ok(PreparedCurrentAutomaticAcpDispatch::StartUnconfirmed { record, refusal })
            }
        }
    }

    /// Consume the original admitted property handoff at this elected
    /// placement. No caller-supplied lease, address, repository, author,
    /// action plan, or callback may substitute for its accepting owner.
    pub async fn execute_current_property_action(
        &self,
        execution: Box<AdmittedPreparedPropertyExecution<'_>>,
        git: &crate::git::service::GitService,
        nonces: &svode_core::page::nonce::WriteNonceRegistry,
    ) -> Result<
        (
            svode_core::routines::model::RoutineRunTerminalStatus,
            svode_core::routines::model::RoutineInvalidationPayload,
        ),
        PropertyActionError,
    > {
        let gate = self
            .startup
            .as_ref()
            .ok_or(PropertyActionError::Unavailable)?;
        if !git.serves_project_runtime(self) {
            return Err(PropertyActionError::Unavailable);
        }
        Box::pin(execution.execute_current(&gate.host, &gate.owner, self, git, nonces)).await
    }

    /// Actual current automatic Collection property handoff. Consumes the
    /// private locked selection and existing property admission owner, but
    /// never obtains the Page action permit or performs a mutation here.
    pub async fn prepare_current_automatic_property_dispatch<'a>(
        &self,
        lifecycle: &Lifecycle,
        git: &'a GitRuntime,
        access: &'a RepositoryAccessState,
        setup: &AgentSetupHost,
        address: &ProjectAddress,
        descriptor: &RoutineOwnerDescriptor,
        request: CurrentAutomaticRoutineRequest<'_>,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedCurrentAutomaticPropertyDispatch<'a>, CurrentAutomaticDispatchError> {
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        if !matches!(&request, CurrentAutomaticRoutineRequest::Event { .. }) {
            return Ok(PreparedCurrentAutomaticPropertyDispatch::NotReady(
                CurrentRoutineDispatch::blocked(
                    RoutineDispatchBlockedCode::UnsupportedAction,
                    "Property dispatch requires a Collection event",
                ),
            ));
        }
        let locked = Box::pin(self.select_current_routine(
            lifecycle,
            git,
            access,
            setup,
            address,
            descriptor,
            CurrentSelectionRequest::Automatic(request),
        ))
        .await?;
        let locked = match locked {
            LockedCurrentRoutineDispatch::Ready(locked) => locked,
            LockedCurrentRoutineDispatch::NotReady(result) => {
                return Ok(PreparedCurrentAutomaticPropertyDispatch::NotReady(result));
            }
        };
        let LockedCurrentRoutineReady {
            ready,
            catalog,
            automatic,
            project: project_guard,
            repository: repo_guard,
        } = *locked;
        let (common, action) = SelectedRoutineSource::from_ready(*ready, catalog);
        let CurrentRoutineAction::UpdateProperties { mutation_paths } = action else {
            return Ok(PreparedCurrentAutomaticPropertyDispatch::NotReady(
                CurrentRoutineDispatch::blocked(
                    RoutineDispatchBlockedCode::UnsupportedAction,
                    "Property dispatch requires update_properties",
                ),
            ));
        };
        let intent = automatic.ok_or_else(denied)?.admission;
        let run = intent.run().map_err(CurrentRoutinePreflightError::from)?;
        if common.source.owner.descriptor.kind != RoutineOwnerKind::Collection
            || run.admission.executor != RoutineExecutionAgent::Runtime
            || run.launch_id.is_some()
            || !matches!(intent.coordination(), AutomaticCoordination::Event { .. })
            || intent.selected_event().is_none()
        {
            return Err(denied().into());
        }
        let selected = CurrentPropertySelection {
            common,
            intent,
            mutation_paths,
            access_owner: access,
        };
        let cli = Box::pin(
            selected
                .common
                .revalidate(gate, lifecycle, git, access, descriptor),
        )
        .await?;
        if let Some(result) = Box::pin(selected.common.recheck_automatic(
            self,
            gate,
            lifecycle,
            access,
            cli,
            descriptor,
            selected.intent(),
            &|| selected.matches_current_before_action(),
        ))
        .await?
        {
            return Ok(PreparedCurrentAutomaticPropertyDispatch::NotReady(result));
        }
        let work = lifecycle
            .admit_current_automatic_work(
                Work::Operation {
                    operation: PROPERTY_ACTION_WORK_OPERATION.into(),
                    address: RequestAddress::Space {
                        project: address.clone(),
                        space_id: selected.space_id().map(str::to_owned),
                    },
                },
                selected.project(),
                selected.intent(),
                service_approved,
            )
            .map_err(CurrentAutomaticDispatchError::Work)?;
        let result = Box::pin(admit_current_property_action(
            &gate.host,
            &gate.owner,
            self,
            lifecycle,
            work,
            selected,
            cli,
        ))
        .await?;
        // Neutral store hold is gone before admission, and neither
        // selection guard is carried into the later Page executor.
        drop(repo_guard);
        drop(project_guard);
        match result {
            PreparedPropertyResult::Admitted(execution) => Ok(
                PreparedCurrentAutomaticPropertyDispatch::Admitted(execution),
            ),
            PreparedPropertyResult::Refused {
                result,
                never_started_cleared,
            } => match result {
                PreparedPropertyRefusal::Local(result) => {
                    Ok(PreparedCurrentAutomaticPropertyDispatch::LocalRefused {
                        refusal: CurrentLocalAutomaticRefusal::Ordinary(result),
                        never_started_cleared,
                    })
                }
                PreparedPropertyRefusal::ClearancePending(record) => {
                    Ok(PreparedCurrentAutomaticPropertyDispatch::LocalRefused {
                        refusal: CurrentLocalAutomaticRefusal::ClearancePending(record),
                        never_started_cleared,
                    })
                }
                PreparedPropertyRefusal::Remote(refusal) => {
                    Ok(PreparedCurrentAutomaticPropertyDispatch::RemoteRefused {
                        refusal,
                        never_started_cleared,
                    })
                }
            },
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
            let blocker = current_blocker(
                gate,
                lifecycle,
                address,
                &owner,
                &source.lease,
                &store,
                &candidate.routine_id,
                Some((git, access, &repository)),
            )
            .await?;
            current()?;
            Ok::<_, CurrentRoutinePreflightError>(blocker.map(|blocker| match blocker {
                RoutineAdmissionBlocker::Nonterminal(run)
                    if run.has_live_writer(&lifecycle.routine_live_evidence()) =>
                {
                    CurrentRoutineDispatch::AlreadyRunning(run)
                }
                RoutineAdmissionBlocker::PendingAutomaticIntent => {
                    CurrentRoutineDispatch::Fenced(CurrentRoutineFence::PendingAutomaticIntent)
                }
                _ => CurrentRoutineDispatch::Fenced(CurrentRoutineFence::Unknown),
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
                manual_request: None,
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
            )?
            .with_selected_event(selected_event.as_ref())?;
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
            if !store.automatic_coordination_is_current(&admission).await? {
                return Ok(not_eligible("Automatic coordination changed or is invalid"));
            }
            // Reject a different nominal slot or a slot that is no longer
            // eligible after waits; do not silently adopt the later winner.
            if let AutomaticCoordination::Schedule {
                expected,
                discarded,
                ..
            } = admission.coordination()
            {
                let due = AutomaticCoordination::due_schedule(
                    &candidate.definition,
                    &candidate.execution_fingerprint,
                    expected,
                    chrono::Utc::now(),
                )?;
                if !due.is_some_and(|(coordination, trigger)| {
                    trigger == metadata.trigger
                        && matches!(coordination,
                        AutomaticCoordination::Schedule { discarded: current, .. }
                        if &current == discarded)
                }) {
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
            Some(CurrentAutomaticIntent { admission })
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
