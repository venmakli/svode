//! Trusted boot-session observation on the local host, not a bridge operation.

use std::{path::PathBuf, sync::Arc};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::project_runtime::CurrentRoutineExecutionCustody;
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::SqlitePool;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_agents::ScopedNoSendRefusal;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use svode_agents::SessionConnectionRootObservation;
use svode_agents::{
    AcpLaunch, AgentRuntime, AgentRuntimeError, ConnectionLease, LaunchRefused, LaunchValues,
    ScopedPrompt, ScopedTerminalOrigin, ScopedTerminalReceipt, SessionTurnWitness,
    host::sessions::AgentSessionHost,
    identity::SessionKey,
    prompt::PromptPart,
    status::StopReason,
    turns::{TurnHold, TurnMark},
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::routines::operational::{RoutineScopedNoSendReason, RoutineScopedNoSendSettlement};
use svode_core::routines::{
    RoutineStoreError,
    boot_witness::{
        LocalBootObservation, RoutineBootScope, RoutineBootWitness, RoutinePhysicalBootBinding,
    },
    model::{
        ResolvedRoutineOwner, RoutineExecutionAgent, RoutineRunAdmission, RoutineRunLaunch,
        RoutineRunReasonCode, RoutineRunRecord, RoutineRunTerminalStatus,
    },
    operational::{
        RoutineProtocolOutcome, RoutineRunChange, RoutineRunChangeResult,
        bind_admitted_execution_scope, change_admitted_run, read_run_by_id,
        record_admitted_run_protocol_outcome, recover_admitted_run_after_boot,
        release_admitted_scope_after_boot, release_admitted_scope_after_process_cessation,
    },
    service::RoutineServiceError,
    store_state::RoutineStoreState,
};
pub use svode_core::runtime::identity::native_observation::BootSessionReadError;
use svode_core::runtime::identity::native_observation::{
    NativeBootPlatform, read_native_boot_session,
};
use svode_core::{
    agent_adapters::AgentId,
    index::IndexKey,
    process::execution_scope::{ExecutionScopePlan, ExecutionScopeWitness},
};

use crate::{
    agent_sessions::{
        begin_accepted_work_origin, bind_session_origin, matches_accepted_work_origin,
    },
    identity::{AcceptedHostWorkWitness, ProjectAddressError, RuntimeHost},
    lifecycle::{Lifecycle, RoutineProducerGeneration, RoutineWorkProtection, Work, WorkLease},
    local::{LocalError, LocalOwner, ProjectLease, ProjectLeaseWitness},
    project_runtime::ProjectRuntime,
};

/// This takes the accepting host's identity, never a client-provided machine
/// or boot ID. The physical project and old-owner guard belongs to recovery.
pub fn observe_local_boot_session(
    host: &RuntimeHost,
) -> Result<LocalBootObservation, BootSessionReadError> {
    let boot = read_native_boot_session()?;
    let machine = host.identity().machine.id;
    match boot.platform() {
        NativeBootPlatform::Macos => boot
            .kernel_uuid()
            .and_then(|id| LocalBootObservation::from_macos_read(machine, id)),
        NativeBootPlatform::Linux => boot
            .kernel_uuid()
            .and_then(|id| LocalBootObservation::from_linux_read(machine, id)),
        NativeBootPlatform::Windows => boot
            .windows_uptime_ms()
            .and_then(|ms| LocalBootObservation::from_windows_uptime_read(machine, ms.get())),
    }
    .ok_or(BootSessionReadError::InvalidIdentity)
}

#[derive(Debug, thiserror::Error)]
pub enum RoutineBootRecoveryError {
    #[error(transparent)]
    Observation(#[from] BootSessionReadError),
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
    #[error("The prior local runtime instance is still alive")]
    OldOwnerLive,
    #[error("The admitted Routine execution has no verified fresh process scope")]
    UnboundExecution,
    #[error("The admitted Routine execution has no available one-shot turn")]
    TurnUnavailable,
}

/// Capture the immutable observation before accepting a spawn. The caller
/// persists it in the existing run admission, never in an already admitted
/// record. The current owner and registered source, not the request or an
/// environment variable, provide the physical binding.
pub fn prepare_bound_boot_witness(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
) -> Result<RoutineBootWitness, RoutineBootRecoveryError> {
    prepare_with_observation(host, owner, lease, scope, observe_local_boot_session(host)?)
}

fn prepare_with_observation(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
    observation: LocalBootObservation,
) -> Result<RoutineBootWitness, RoutineBootRecoveryError> {
    if scope.runtime.instance_id != host.identity().instance_id {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    let (source, binding) = resolve_physical_source(host, owner, lease, scope)?;
    // A new admission needs a real current owner. Recovery below never
    // requires the definition (or its collection) to still exist.
    use svode_core::routines::{
        model::{RoutineOwnerInputKind, RoutineOwnerKind},
        service::resolve_owner,
    };
    let input_kind = match scope.owner.kind {
        RoutineOwnerKind::Project | RoutineOwnerKind::Space => {
            RoutineOwnerInputKind::RegisteredSpace
        }
        RoutineOwnerKind::Collection => RoutineOwnerInputKind::CollectionDirectory,
    };
    let current = resolve_owner(
        &source.project_path,
        &source.space_path,
        &scope.owner.space_id,
        &scope.owner.owner_path,
        input_kind,
    )?;
    if current.descriptor != scope.owner {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    RoutineBootWitness::new_bound(scope.clone(), observation, binding)
        .ok_or(RoutineBootRecoveryError::WrongScope)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod marked_admission;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use marked_admission::{
    AdmittedPreparedRoutineExecution, PreparedAutomaticAdmissionResult,
    PreparedManualAdmissionResult, PreparedRemoteAdmissionResult, PreparedRemoteRefusal,
    PreparedRoutineAdmissionError,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use marked_admission::{MarkedAutomaticStart, VerifiedNeverStartedRoutine};

struct ScopedStartHandoff<'a> {
    execution: StartedLocalRoutineExecution,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    automatic: Option<MarkedAutomaticStart<'a>>,
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    lifetime: std::marker::PhantomData<&'a ()>,
}

enum PreparedStart<'a> {
    Legacy(std::marker::PhantomData<&'a ()>),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Marked(Box<marked_admission::MarkedStart<'a>>),
}

/// Re-observe the same accepting owner, original physical source and
/// protected store for pre-admission and scoped start. This never opens
/// a new source or accepts a different owner/lease generation. Windows
/// may advance the native sample of this exact verified live owner.
fn recheck_prepared_source(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_runtime: &ProjectRuntime,
    scope: &RoutineBootScope,
    boot: &RoutineBootWitness,
    lease_generation: &ProjectLeaseWitness,
    observation: impl FnOnce() -> Result<LocalBootObservation, BootSessionReadError>,
) -> Result<ResolvedRoutineOwner, RoutineBootRecoveryError> {
    if !lease.matches_generation(lease_generation)
        || !boot.matches_reobservation_for_live_owner(&prepare_with_observation(
            host,
            owner,
            lease,
            scope,
            observation()?,
        )?)
    {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    let (source, _) = resolve_physical_source(host, owner, lease, scope)?;
    if !project_runtime.routines().is_protected()
        || !project_runtime.owns_project_lease(&source.project_path, lease)
    {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    Ok(source)
}

/// The sole host-side process preparation for one local ACP Routine run.
/// Its random scope intent must be part of the *initial* committed
/// admission. It is consumed once and cannot be rebuilt from a stored ID.
pub struct PreparedLocalRoutineExecution {
    scope: RoutineBootScope,
    boot: RoutineBootWitness,
    plan: ExecutionScopePlan,
    lease_generation: ProjectLeaseWitness,
}

impl PreparedLocalRoutineExecution {
    pub fn prepare(
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        scope: RoutineBootScope,
    ) -> Result<Self, RoutineBootRecoveryError> {
        Self::prepare_with_boot(host, owner, lease, scope, observe_local_boot_session(host)?)
    }

    fn prepare_with_boot(
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        scope: RoutineBootScope,
        observation: LocalBootObservation,
    ) -> Result<Self, RoutineBootRecoveryError> {
        let boot = prepare_with_observation(host, owner, lease, &scope, observation)?;
        Ok(Self {
            scope,
            boot,
            plan: ExecutionScopePlan::new(),
            lease_generation: lease.observe_generation(),
        })
    }

    /// Put both fields into the existing admission before committing it;
    /// never retrofit the intent to a previous run.
    pub fn bind_initial_admission(
        &self,
        admission: &mut RoutineRunAdmission,
    ) -> Result<(), RoutineBootRecoveryError> {
        if admission.runtime != self.scope.runtime
            || admission.project_id != self.scope.project_id
            || admission.owner != self.scope.owner
            || !matches!(admission.executor, RoutineExecutionAgent::Agent { .. })
            || admission.boot_witness.is_some()
            || admission.execution_scope_id.is_some()
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        admission.boot_witness = Some(self.boot.clone());
        admission.execution_scope_id = Some(self.plan.id());
        Ok(())
    }

    /// The caller owns initial admission and launch resolution. The actual
    /// already accepted Work and physical lease are protected in the same
    /// lifecycle before any scope preparation or process effect. This is
    /// not a dispatcher and is not routed over R2.
    pub async fn start(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
    ) -> Result<StartedLocalRoutineExecution, LaunchRefused> {
        self.start_with_reader(
            host,
            owner,
            lease,
            project_runtime,
            lifecycle,
            work,
            agents,
            launch,
            values,
            || observe_local_boot_session(host),
        )
        .await
    }

    async fn start_with_reader(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
        read_boot: impl Fn() -> Result<LocalBootObservation, BootSessionReadError>,
    ) -> Result<StartedLocalRoutineExecution, LaunchRefused> {
        self.start_with_admission(
            host,
            owner,
            lease,
            project_runtime,
            lifecycle,
            work,
            agents,
            launch,
            values,
            read_boot,
            PreparedStart::Legacy(std::marker::PhantomData),
        )
        .await
        .map(|handoff| handoff.execution)
    }

    async fn start_with_admission<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
        read_boot: impl Fn() -> Result<LocalBootObservation, BootSessionReadError>,
        start: PreparedStart<'a>,
    ) -> Result<ScopedStartHandoff<'a>, LaunchRefused> {
        let refuse = |error: RoutineBootRecoveryError| LaunchRefused {
            error: AgentRuntimeError::Spawn {
                message: error.to_string(),
            },
            left: None,
        };
        let PreparedLocalRoutineExecution {
            scope,
            boot,
            plan,
            lease_generation,
        } = self;
        let observe = || {
            recheck_prepared_source(
                host,
                owner,
                lease,
                project_runtime,
                &scope,
                &boot,
                &lease_generation,
                &read_boot,
            )
        };
        let source = observe().map_err(refuse)?;
        let cwd = std::fs::canonicalize(&launch.cwd)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        let project = std::fs::canonicalize(&source.project_path)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        if !cwd.starts_with(&project) {
            return Err(refuse(RoutineBootRecoveryError::WrongScope));
        }
        let mut launch = launch;
        launch.cwd.clone_from(&cwd);
        let launch_folder = same_file::Handle::from_path(&cwd)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        let agent = launch.agent.clone();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let PreparedStart::Marked(marked) = &start {
            marked
                .verify_marker(host, owner, lease, project_runtime)
                .await
                .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        }
        let pool = project_runtime
            .routines()
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await
            .map_err(|error| refuse(error.into()))?;
        let record = read_run_by_id(&pool, &scope.routine_run_id)
            .await
            .map_err(|error| refuse(error.into()))?
            .ok_or_else(|| refuse(RoutineBootRecoveryError::UnboundExecution))?;
        if !record.matches_unbound_execution_scope(&scope, &boot, plan.id())
            || record.admission.as_ref().is_none_or(|admission| {
                !matches!(&admission.executor, RoutineExecutionAgent::Agent { agent: Some(expected), .. } if expected == &agent)
            })
        {
            return Err(refuse(RoutineBootRecoveryError::UnboundExecution));
        }
        // Protect only the exact Work admitted by this accepting lifecycle,
        // with the actual launch cwd/agent and the original physical claim.
        // An unrelated provisional or already-linked session is not this
        // fresh process. No new work ID/claim or process is made here.
        let accepted = host
            .observe_accepted_agent_work(lifecycle, owner, work, lease)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        if accepted.project() != &host.local_project_address(scope.project_id.clone())
            || !matches!(accepted.work(), Work::AgentTurn { agent: a, session: None, cwd: d }
                if a == &agent && d.canonicalize().ok().as_ref() == Some(&cwd))
        {
            return Err(refuse(RoutineBootRecoveryError::WrongScope));
        }
        host.validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut retained_marker = None;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut marked_automatic = None;
        let (accepted, protection) = match start {
            PreparedStart::Legacy(_) => {
                let protection = lifecycle
                    .protect_routine_work(
                        work,
                        accepted.project(),
                        accepted.work(),
                        lease,
                        &source.project_path,
                        &scope,
                        plan.id(),
                    )
                    .ok_or_else(|| refuse(RoutineBootRecoveryError::WrongScope))?;
                (accepted, protection)
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            PreparedStart::Marked(marked) => {
                if marked.accepted.work_id() != accepted.work_id()
                    || marked.accepted.work() != accepted.work()
                    || !same_admitted_identity(&marked.record, &record)
                    || (marked.automatic.is_some() && marked.record != record)
                    || !marked.protection.matches(lease, &scope, plan.id())
                    || host
                        .validate_accepted_agent_work(lifecycle, owner, lease, &marked.accepted)
                        .is_err()
                {
                    return Err(refuse(RoutineBootRecoveryError::WrongScope));
                }
                let marked_admission::MarkedStart {
                    marker,
                    accepted,
                    protection,
                    automatic,
                    ..
                } = *marked;
                retained_marker = Some(marker);
                marked_automatic = automatic;
                (accepted, protection)
            }
        };
        // From this point, even a lost response, launch refusal, cancellation
        // or dropped settlement object leaves the protection in Lifecycle.
        let protected = &protection;
        let admitted = &record;
        let launch_scope_id = plan.id();
        let accepted_work = &accepted;
        // Recheck physical ownership under the same lease after preparing
        // the OS scope; then make the scope binding crash-durable before
        // the common process owner can release its gate.
        let bind_scope = &scope;
        let bind_boot = &boot;
        let bind_cwd = &cwd;
        let bind_source = &source;
        let bind_pool = &pool;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let marker = retained_marker.as_ref();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let bind_automatic = marked_automatic.as_ref();
        let verify_source = || {
            let current = observe()?;
            if !protected.matches(lease, bind_scope, launch_scope_id)
                || host
                    .validate_accepted_agent_work(lifecycle, owner, lease, accepted_work)
                    .is_err()
                || bind_pool.is_closed()
                || bind_source.index_key != current.index_key
                || std::fs::canonicalize(bind_cwd).ok().as_ref() != Some(bind_cwd)
                || same_file::Handle::from_path(bind_cwd).ok().as_ref() != Some(&launch_folder)
            {
                return Err(RoutineBootRecoveryError::WrongScope);
            }
            Ok(current)
        };
        // Keep the same protected source and exact row across pending-origin
        // preparation, the native launch, and its durable attribution.
        let verify_origin_source = async |bound: bool| {
            let current = verify_source()?;
            project_runtime
                .routines()
                .reopen_current_verified(&current.index_key, &current.space_path)
                .await?;
            verify_source()?;
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(marker) = marker {
                owner
                    .verify_routine_discovery(host, lease, project_runtime, marker)
                    .await
                    .map_err(|_| RoutineBootRecoveryError::WrongScope)?;
            }
            verify_source()?;
            let current_record = read_run_by_id(bind_pool, &bind_scope.routine_run_id)
                .await?
                .ok_or(RoutineBootRecoveryError::UnboundExecution)?;
            verify_source()?;
            if !same_admitted_identity(admitted, &current_record)
                || current_record.terminal_status.is_some()
                || current_record.first_prompt_at.is_some()
                || current_record.source_session_id.is_some()
                || current_record.scope_cessation_at.is_some()
                || if bound {
                    !current_record
                        .execution_scope
                        .as_ref()
                        .is_some_and(|scope| scope.id == launch_scope_id && scope.valid())
                } else {
                    !current_record.matches_unbound_execution_scope(
                        bind_scope,
                        bind_boot,
                        launch_scope_id,
                    )
                }
            {
                return Err(RoutineBootRecoveryError::UnboundExecution);
            }
            Ok::<_, RoutineBootRecoveryError>(current_record)
        };
        verify_origin_source(false).await.map_err(refuse)?;
        let origin_failure = |error: crate::error::AppError| LaunchRefused {
            error: AgentRuntimeError::Spawn {
                message: error.to_string(),
            },
            left: None,
        };
        let origin = begin_accepted_work_origin(host, accepted_work)
            .await
            .map_err(origin_failure)?;
        verify_origin_source(false).await.map_err(refuse)?;
        let bind = |witness: ExecutionScopeWitness| async move {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(marker) = marker {
                owner
                    .verify_routine_discovery(host, lease, project_runtime, marker)
                    .await
                    .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope).error)?;
            }
            let current = verify_source().map_err(|error| refuse(error).error)?;
            project_runtime
                .routines()
                .reopen_current_verified(&current.index_key, &current.space_path)
                .await
                .map_err(|error| refuse(error.into()).error)?;
            verify_source().map_err(|error| refuse(error).error)?;
            let current_record = read_run_by_id(bind_pool, &bind_scope.routine_run_id)
                .await
                .map_err(|err| refuse(err.into()).error)?;
            if !current_record
                .as_ref()
                .is_some_and(|current| same_admitted_identity(admitted, current))
            {
                return Err(refuse(RoutineBootRecoveryError::UnboundExecution).error);
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(marker) = marker {
                owner
                    .verify_routine_discovery(host, lease, project_runtime, marker)
                    .await
                    .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope).error)?;
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            let result = match bind_automatic {
                Some(marked_admission::MarkedAutomaticStart::Local {
                    automatic: local,
                    repository,
                }) => {
                    if let Some(repository) = repository
                        && !repository.verify_current(None).await.unwrap_or(false)
                    {
                        return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
                    }
                    svode_core::routines::operational::bind_marked_local_automatic_execution_scope(
                        bind_pool, bind_scope, bind_boot, &witness, &local.0, local.1, admitted,
                    )
                    .await
                }
                Some(marked_admission::MarkedAutomaticStart::Remote { action, repository }) => {
                    if !action.verify_repository(repository).await.unwrap_or(false) {
                        return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
                    }
                    if let Some(marker) = marker {
                        owner
                            .verify_routine_discovery(host, lease, project_runtime, marker)
                            .await
                            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope).error)?;
                    }
                    svode_core::routines::operational::bind_marked_remote_automatic_execution_scope(
                        bind_pool, bind_scope, bind_boot, &witness, action,
                    )
                    .await
                }
                None => {
                    bind_admitted_execution_scope(bind_pool, bind_scope, bind_boot, &witness).await
                }
            };
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            let result =
                bind_admitted_execution_scope(bind_pool, bind_scope, bind_boot, &witness).await;
            let result = result.map_err(|error| refuse(error.into()).error)?;
            if result != RoutineRunChangeResult::Applied {
                return Err(refuse(RoutineBootRecoveryError::UnboundExecution).error);
            }
            // Binding may also have waited for SQLite. The actual marked
            // process gate must still observe the same marker/store/Work
            // after commit, before allowing the agent to activate.
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(marker) = marker {
                if let Some(automatic) = bind_automatic
                    && !automatic.verify_repository().await
                {
                    return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
                }
                owner
                    .verify_routine_discovery(host, lease, project_runtime, marker)
                    .await
                    .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope).error)?;
                verify_source().map_err(|error| refuse(error).error)?;
            }
            Ok(())
        };
        let (session, connection) = match agents
            .launch_prepared_session(&scope.launch_id, launch, &cwd, values, plan, bind)
            .await
        {
            Ok(started) => started,
            Err(refused) => {
                // The existing native refusal may leave one actual session.
                // Attribute only that exact result, never an inferred key.
                if let Some(left) = &refused.left {
                    if left.agent != agent {
                        return Err(refuse(RoutineBootRecoveryError::WrongScope));
                    }
                    verify_origin_source(true).await.map_err(refuse)?;
                    bind_session_origin(Some(origin), left)
                        .await
                        .map_err(origin_failure)?;
                    verify_origin_source(true).await.map_err(refuse)?;
                    if !matches_accepted_work_origin(host, accepted_work, left)
                        .map_err(origin_failure)?
                    {
                        return Err(refuse(RoutineBootRecoveryError::WrongScope));
                    }
                }
                return Err(refused);
            }
        };
        let attribution = async {
            let verify = async || {
                let record = verify_origin_source(true).await.map_err(refuse)?;
                if session.agent != agent
                    || !connection.is_open()
                    || !connection.execution_scope().is_some_and(|witness| {
                        !witness.awaiting_activation()
                            && record.execution_scope.as_ref() == Some(witness.observation())
                    })
                    || !agents
                        .runtime()
                        .session_workdir(&session)
                        .is_ok_and(|path| accepted_work.matches_workdir(&path))
                {
                    return Err(refuse(RoutineBootRecoveryError::WrongScope));
                }
                Ok(())
            };
            verify().await?;
            bind_session_origin(Some(origin), &session)
                .await
                .map_err(origin_failure)?;
            verify().await?;
            if !matches_accepted_work_origin(host, accepted_work, &session)
                .map_err(origin_failure)?
            {
                return Err(refuse(RoutineBootRecoveryError::WrongScope));
            }
            Ok(())
        }
        .await;
        if let Err(refused) = attribution {
            // No origin or no current attribution cannot make a Ready
            // session. Close only the exact scoped connection; without an
            // attributable session there is no canonical no-send link.
            let _ = agents
                .runtime()
                .close_connection(connection.connection())
                .await;
            return Err(refused);
        }
        Ok(ScopedStartHandoff {
            execution: StartedLocalRoutineExecution {
                scope,
                boot,
                lease_generation,
                admitted: record,
                accepted,
                protected: protection,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                discovery_marker: retained_marker,
                store: project_runtime.routines().clone(),
                key: source.index_key,
                pool,
                agents: agents.runtime().clone(),
                session,
                connection,
                turn: LocalRoutineTurn::Ready,
                #[cfg(feature = "test-support")]
                link_wait_for_test: None,
            },
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            automatic: marked_automatic,
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            lifetime: std::marker::PhantomData,
        })
    }
}

/// The one actual scoped connection already started for this admitted run.
/// The existing ConnectionLease is carried forward, not reacquired. This
/// object holds only an opaque weak handle to its existing retained Work;
/// it creates no additional work, claim or dispatch authority.
pub struct StartedLocalRoutineExecution {
    scope: RoutineBootScope,
    boot: RoutineBootWitness,
    // The existing lifecycle entry holds the actual accepting claim.
    // These observations never keep it alive by themselves.
    lease_generation: ProjectLeaseWitness,
    admitted: RoutineRunRecord,
    accepted: AcceptedHostWorkWitness,
    protected: RoutineWorkProtection,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    discovery_marker: Option<crate::local::RoutineDiscoveryMarker>,
    store: Arc<RoutineStoreState>,
    key: IndexKey,
    pool: SqlitePool,
    agents: AgentRuntime,
    session: SessionKey,
    connection: ConnectionLease,
    turn: LocalRoutineTurn,
    #[cfg(feature = "test-support")]
    link_wait_for_test: Option<Arc<tokio::sync::Notify>>,
}

/// Prepared observation of the actual scoped prompt. It is independent of
/// the terminal receipt and owns neither a Work, scope, route nor process.
#[derive(Clone)]
pub struct RoutinePromptProducer {
    scope: RoutineBootScope,
    scope_id: uuid::Uuid,
    work_id: u64,
    generation: RoutineProducerGeneration,
    turn: SessionTurnWitness,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native_root: Option<SessionConnectionRootObservation>,
}

impl RoutinePromptProducer {
    pub fn scope(&self) -> &RoutineBootScope {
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

    /// The optional original pre-sample, never a new observation after
    /// acceptance. It is not by itself current caller evidence.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn native_root(&self) -> Option<&SessionConnectionRootObservation> {
        self.native_root.as_ref()
    }

    /// Recheck against the actual existing execution/store and original
    /// source. A retained terminal fence, even if it still owns the claim,
    /// is not a producer.
    pub async fn validate(
        &self,
        execution: &StartedLocalRoutineExecution,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<(), RoutineBootRecoveryError> {
        if self.scope != execution.scope
            || self.work_id != execution.accepted.work_id()
            || !execution.protected.matches_producer_publication(self)
            || execution.turn.accepted_turn_id() != Some(self.turn_id())
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let record = execution
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        execution.require_link(&record, &execution.catalog_session_id()?)?;
        let (cwd, scope_id, generation) =
            execution.observe_actionable_source(host, owner, lease, &record)?;
        if scope_id != self.scope_id
            || !self.generation.matches(&generation)
            || !execution.matches_producer_turn(&self.turn, &cwd, scope_id)
            || !execution.agents.is_current_session_turn(&self.turn)
            || !execution.protected.matches_producer_publication(self)
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        Ok(())
    }

    /// Request cancellation from the original accepted producer only
    /// after revalidating its exact Work, store and current scoped turn.
    pub(crate) async fn cancel_current(
        &self,
        execution: &StartedLocalRoutineExecution,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<(), RoutineBootRecoveryError> {
        self.validate(execution, host, owner, lease, project_runtime)
            .await?;
        if !execution.agents.cancel_current_scoped_turn(&self.turn) {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        Ok(())
    }

    /// Revalidate the original optional sample with its own actual scoped
    /// connection/turn and verified source/row before and after native
    /// observation. Even a live scoped root is not cessation evidence.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub async fn validate_native_root(
        &self,
        execution: &StartedLocalRoutineExecution,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<&SessionConnectionRootObservation, RoutineBootRecoveryError> {
        let root = self
            .native_root()
            .ok_or(RoutineBootRecoveryError::WrongScope)?;
        self.validate(execution, host, owner, lease, project_runtime)
            .await?;
        if !root.is_for_turn(&self.turn)
            || !execution.agents.is_current_session_connection_root(root)
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        self.validate(execution, host, owner, lease, project_runtime)
            .await?;
        Ok(root)
    }
}

// The existing async turn task owns its ordinary hold until completion.
// Include only a weak protection handle so producer eligibility ends even
// when the consumer never observes the receipt (no second WorkLease).
struct ProtectedTurnHold {
    _hold: Option<TurnHold>,
    _protection: RoutineWorkProtection,
}

/// Immutable accepted-row identity, independent of projection/history and
/// the later verified execution-scope field.
fn same_admitted_identity(initial: &RoutineRunRecord, current: &RoutineRunRecord) -> bool {
    initial.routine_run_id == current.routine_run_id
        && initial.routine_id == current.routine_id
        && initial.owner_path == current.owner_path
        && initial.launch_id == current.launch_id
        && initial.source == current.source
        && initial.created_at == current.created_at
        && initial.launch == current.launch
        && initial.trigger_type == current.trigger_type
        && initial.definition_fingerprint == current.definition_fingerprint
        && initial.definition_json == current.definition_json
        && initial.admission == current.admission
        && initial.operation_key == current.operation_key
}

/// Produced only after the exact positive release transaction and its
/// verified readback. Lifecycle can consume this opaque generation, never
/// a historical outcome or a public numeric Work identifier.
pub(crate) struct VerifiedRoutineScopeRelease<'a> {
    protection: &'a RoutineWorkProtection,
    scope: &'a RoutineBootScope,
    scope_id: uuid::Uuid,
}

impl VerifiedRoutineScopeRelease<'_> {
    pub(crate) fn protection(&self) -> &RoutineWorkProtection {
        self.protection
    }
    pub(crate) fn scope(&self) -> &RoutineBootScope {
        self.scope
    }
    pub(crate) fn scope_id(&self) -> uuid::Uuid {
        self.scope_id
    }
}

/// Consume only this previously verified scope's original Work generation.
/// The marked caller reaches this helper only after the actual marker
/// clearance owner has completed its positive readback.
fn release_verified_scope_work(
    protection: &RoutineWorkProtection,
    scope: &RoutineBootScope,
    scope_id: uuid::Uuid,
) -> Result<(), RoutineBootRecoveryError> {
    let readback = VerifiedRoutineScopeRelease {
        protection,
        scope,
        scope_id,
    };
    if !protection.release_verified(&readback) {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    Ok(())
}

enum LocalRoutineTurn {
    Ready,
    Accepted(ScopedPrompt),
    AwaitingTerminal {
        turn_id: String,
    },
    Received {
        turn_id: String,
        observed_at: DateTime<Utc>,
        receipt: Box<ScopedTerminalReceipt>,
    },
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Refused(Box<RetainedNoSendRefusal>),
    Consumed,
}

impl LocalRoutineTurn {
    fn accepted_turn_id(&self) -> Option<&str> {
        match self {
            Self::Accepted(prompt) => Some(prompt.turn_id()),
            Self::AwaitingTerminal { turn_id } => Some(turn_id),
            _ => None,
        }
    }
}

/// The original one-shot receiver, moved out of its accepted execution so
/// the host need not hold that execution's validation lock while waiting.
/// Its existing weak protection revokes the producer even if abandoned.
pub struct RoutineTerminalWait {
    prompt: ScopedPrompt,
    protection: RoutineWorkProtection,
}

/// The completed original wait, including an unconfirmed result. Neither
/// the time nor the (possibly absent) receipt can be supplied by a caller.
pub struct RoutineTerminalObservation {
    turn_id: String,
    observed_at: DateTime<Utc>,
    receipt: Option<ScopedTerminalReceipt>,
    protection: RoutineWorkProtection,
}

impl RoutineTerminalWait {
    pub async fn observe(self) -> RoutineTerminalObservation {
        let Self { prompt, protection } = self;
        let turn_id = prompt.turn_id().to_owned();
        let receipt = prompt.terminal().await;
        protection.deactivate_producer();
        RoutineTerminalObservation {
            turn_id,
            // Time the host observed the exact response, not a fabricated
            // earlier wall-clock prompt-send timestamp.
            observed_at: Utc::now(),
            receipt,
            protection,
        }
    }
}

// The one actual irreversible no-send proof and immutable core settlement
// data remain on this original execution. They permit settlement-only
// retries, not a new task, protocol receipt, scope release or marker removal.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct RetainedNoSendRefusal {
    proof: ScopedNoSendRefusal,
    settlement: RoutineScopedNoSendSettlement,
}

impl StartedLocalRoutineExecution {
    /// The durable marker of a prepared admission is carried forward
    /// for the existing exact positive clearance owner. It conveys no scope
    /// release authority, even after the turn has settled.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn discovery_marker(&self) -> Option<&crate::local::RoutineDiscoveryMarker> {
        self.discovery_marker.as_ref()
    }

    pub fn session(&self) -> &SessionKey {
        &self.session
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn original_work_id(&self) -> u64 {
        self.accepted.work_id()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn accepted_agent_work(&self) -> &AcceptedHostWorkWitness {
        &self.accepted
    }

    pub fn connection(&self) -> &ConnectionLease {
        &self.connection
    }

    fn scope_witness(&self) -> Result<ExecutionScopeWitness, RoutineBootRecoveryError> {
        self.connection
            .execution_scope()
            .filter(|witness| !witness.awaiting_activation())
            .ok_or(RoutineBootRecoveryError::UnboundExecution)
    }

    fn observe_binding(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<ResolvedRoutineOwner, RoutineBootRecoveryError> {
        if self.scope.runtime.instance_id != host.identity().instance_id
            || !lease.matches_generation(&self.lease_generation)
            || !Arc::ptr_eq(&self.store, project_runtime.routines())
            || !self.store.is_protected()
            || self.pool.is_closed()
            || !self
                .admitted
                .admission
                .as_ref()
                .and_then(|a| a.execution_scope_id)
                .is_some_and(|id| self.protected.matches(lease, &self.scope, id))
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let (source, binding) = resolve_physical_source(host, owner, lease, &self.scope)?;
        // The definition need not survive the accepted work. Re-observe
        // the physical registered source, not today's Routine definition.
        let boot = RoutineBootWitness::new_bound(
            self.scope.clone(),
            observe_local_boot_session(host)?,
            binding,
        )
        .ok_or(RoutineBootRecoveryError::WrongScope)?;
        if source.index_key != self.key
            || !self.boot.matches_reobservation_for_live_owner(&boot)
            || !project_runtime.owns_project_lease(&source.project_path, lease)
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        Ok(source)
    }

    async fn verified_record(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<RoutineRunRecord, RoutineBootRecoveryError> {
        let source = self.observe_binding(host, owner, lease, project_runtime)?;
        self.store
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await?;
        // The existing store serializes close/reopen for the key. Never
        // adopt a new incarnation if the admitted pool was closed.
        self.observe_binding(host, owner, lease, project_runtime)?;
        let record = read_run_by_id(&self.pool, &self.scope.routine_run_id)
            .await?
            .ok_or(RoutineBootRecoveryError::UnboundExecution)?;
        let current = self.observe_binding(host, owner, lease, project_runtime)?;
        self.store
            .reopen_current_verified(&current.index_key, &current.space_path)
            .await?;
        self.observe_binding(host, owner, lease, project_runtime)?;
        let witness = self.scope_witness()?;
        if !same_admitted_identity(&self.admitted, &record)
            || record.routine_run_id != self.scope.routine_run_id
            || record.routine_id != self.scope.routine_id
            || record.launch_id != self.scope.launch_id
            || record.launch != RoutineRunLaunch::Acp
            || record.source != self.session.agent
            || record.execution_scope.as_ref() != Some(witness.observation())
            || record.admission.as_ref().is_none_or(|admission| {
                admission.project_id != self.scope.project_id
                    || admission.owner != self.scope.owner
                    || admission.runtime != self.scope.runtime
                    || admission.boot_witness.as_ref() != Some(&self.boot)
                    || admission.execution_scope_id != Some(witness.observation().id)
                    || !matches!(&admission.executor, RoutineExecutionAgent::Agent { agent: Some(expected), .. } if expected == &self.session.agent)
            })
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        Ok(record)
    }

    fn catalog_session_id(&self) -> Result<String, RoutineBootRecoveryError> {
        let agent = AgentId::parse(&self.session.agent)
            .map_err(|_| RoutineBootRecoveryError::WrongScope)?;
        Ok(crate::agent_sessions::catalog_session_id(
            &agent,
            &self.session,
        ))
    }

    fn require_session_origin(&self, host: &RuntimeHost) -> Result<(), RoutineBootRecoveryError> {
        if matches_accepted_work_origin(host, &self.accepted, &self.session).unwrap_or(false) {
            Ok(())
        } else {
            Err(RoutineBootRecoveryError::WrongScope)
        }
    }

    async fn require_origin_before_prompt(
        &mut self,
        host: &RuntimeHost,
    ) -> Result<(), RoutineBootRecoveryError> {
        if let Err(error) = self.require_session_origin(host) {
            self.turn = LocalRoutineTurn::Consumed;
            self.protected.deactivate_producer();
            let _ = self
                .agents
                .close_connection(self.connection.connection())
                .await;
            return Err(error);
        }
        Ok(())
    }

    fn require_link(
        &self,
        record: &RoutineRunRecord,
        catalog_id: &str,
    ) -> Result<(), RoutineBootRecoveryError> {
        if record.source_session_id.as_deref() != Some(self.session.session_id.as_str())
            || record.agent_session_id != catalog_id
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        Ok(())
    }

    /// Verify the same originally accepted work source independently of
    /// its actionability. A retained no-send fence has no producer, but
    /// its exact original physical claim/cwd must remain verifiable.
    fn observe_original_workdir(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
    ) -> Result<PathBuf, RoutineBootRecoveryError> {
        host.validate_accepted_agent_work_source(owner, lease, &self.accepted)
            .map_err(|_| RoutineBootRecoveryError::WrongScope)?;
        let Work::AgentTurn {
            agent,
            session: None,
            cwd,
        } = self.accepted.work()
        else {
            return Err(RoutineBootRecoveryError::WrongScope);
        };
        let cwd = cwd
            .canonicalize()
            .map_err(|_| RoutineBootRecoveryError::WrongScope)?;
        if agent != &self.session.agent || !self.accepted.matches_workdir(&cwd) {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        Ok(cwd)
    }

    /// Fresh durable and physical checks precede the narrow in-process
    /// acceptance callback. This also verifies the original Work's actual
    /// working directory, independently from the Routine owner's Space.
    fn observe_actionable_source(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        record: &RoutineRunRecord,
    ) -> Result<(PathBuf, uuid::Uuid, RoutineProducerGeneration), RoutineBootRecoveryError> {
        if record.terminal_status.is_some()
            || record.first_prompt_at.is_some()
            || record.scope_cessation_at.is_some()
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        let cwd = self.observe_original_workdir(host, owner, lease)?;
        let scope_id = self.scope_witness()?.observation().id;
        let generation = self
            .accepted
            .observe_routine_producer(&self.protected, lease, &self.scope, scope_id)
            .ok_or(RoutineBootRecoveryError::WrongScope)?;
        Ok((cwd, scope_id, generation))
    }

    // Only exact cached in-process observations under agent admission
    // locks; no filesystem/SQLite work or acquisition of another lease.
    fn matches_producer_turn(
        &self,
        turn: &SessionTurnWitness,
        cwd: &std::path::Path,
        scope_id: uuid::Uuid,
    ) -> bool {
        turn.session() == &self.session
            && turn.workdir() == cwd
            && turn
                .execution_scope()
                .is_some_and(|scope| scope.id == scope_id)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn ready_for_first_prompt(&self) -> bool {
        matches!(self.turn, LocalRoutineTurn::Ready)
    }

    /// Explicit actual local owner abort before attempting the one prompt.
    /// Later GitWork preparation failures use this path, not a fabricated
    /// ACP terminal response. Cancellation/unknown during verification
    /// cannot return this original Ready execution to dispatch.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn abort_before_prompt(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        reason: RoutineScopedNoSendReason,
        detail: &str,
    ) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        if !matches!(self.turn, LocalRoutineTurn::Ready) {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        self.turn = LocalRoutineTurn::Consumed;
        self.protected.deactivate_producer();
        let before = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        if let Err(error) = self.require_session_origin(host) {
            let _ = self
                .agents
                .close_connection(self.connection.connection())
                .await;
            return Err(error);
        }
        let cwd = self.observe_original_workdir(host, owner, lease)?;
        let catalog_id = self.catalog_session_id()?;
        if before.terminal_status.is_some()
            || before.first_prompt_at.is_some()
            || before.scope_cessation_at.is_some()
            || before.source_session_id.as_deref().is_some_and(|actual| {
                actual != self.session.session_id || before.agent_session_id != catalog_id
            })
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        let proof = self
            .agents
            .abort_scoped_before_prompt(&self.connection, &self.session)
            .ok_or(RoutineBootRecoveryError::UnboundExecution)?;
        self.retain_no_send(proof, before, &cwd, reason, detail, &catalog_id)?;
        self.settle_no_send_refusal(host, owner, lease, project_runtime)
            .await
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn retain_no_send(
        &mut self,
        proof: ScopedNoSendRefusal,
        before: RoutineRunRecord,
        cwd: &std::path::Path,
        reason: RoutineScopedNoSendReason,
        detail: &str,
        catalog_id: &str,
    ) -> Result<(), RoutineBootRecoveryError> {
        if !matches!(self.turn, LocalRoutineTurn::Consumed)
            || !proof.is_for(&self.agents, &self.connection, &self.session)
            || proof.scope().observation() != self.scope_witness()?.observation()
            || proof.workdir() != cwd
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let settlement = RoutineScopedNoSendSettlement::new(
            before,
            Utc::now(),
            reason,
            detail,
            &self.session.session_id,
            catalog_id,
        )
        .ok_or(RoutineBootRecoveryError::UnboundExecution)?;
        self.protected.deactivate_producer();
        self.turn =
            LocalRoutineTurn::Refused(Box::new(RetainedNoSendRefusal { proof, settlement }));
        Ok(())
    }

    /// Retry only the immutable retained local no-send refusal's terminal
    /// transaction/readback. A different row/link, missing marker/source,
    /// new claim or unverified attempt leaves the existing scope fenced.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn settle_no_send_refusal(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        let LocalRoutineTurn::Refused(refusal) = &self.turn else {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        };
        let before = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        if &before != refusal.settlement.before() && !refusal.settlement.matches_readback(&before) {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        let current = || {
            self.require_session_origin(host).is_ok()
                && self
                    .observe_binding(host, owner, lease, project_runtime)
                    .is_ok()
                && self
                    .observe_original_workdir(host, owner, lease)
                    .is_ok_and(|cwd| cwd == refusal.proof.workdir())
                && refusal
                    .proof
                    .is_for(&self.agents, &self.connection, &self.session)
                && self
                    .scope_witness()
                    .is_ok_and(|scope| scope.observation() == refusal.proof.scope().observation())
        };
        if !current() {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let witness = self.scope_witness()?;
        // The same native marker/cache transaction remains held through
        // the refusal, but this continuation can never clear a marker.
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let result = if let Some(marker) = &self.discovery_marker {
            owner
                .record_live_marked_scoped_no_send(
                    host,
                    lease,
                    project_runtime,
                    marker,
                    &witness,
                    &refusal.settlement,
                    &current,
                )
                .await
                .map_err(|error| match error {
                    crate::local::RoutineDiscoveryError::Store(error) => {
                        RoutineBootRecoveryError::Store(error)
                    }
                    _ => RoutineBootRecoveryError::WrongScope,
                })?
        } else {
            self.record_unmarked_no_send(
                host,
                owner,
                lease,
                project_runtime,
                &witness,
                refusal,
                &current,
            )
            .await?
        };
        if matches!(
            result,
            RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
        ) {
            // Outside the held cache/namespace, reobserve the same actual
            // physical owner and complete immutable terminal row.
            let after = self
                .verified_record(host, owner, lease, project_runtime)
                .await?;
            if !current() || !refusal.settlement.matches_readback(&after) {
                return Ok(RoutineRunChangeResult::InvalidTransition);
            }
        }
        Ok(result)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn record_unmarked_no_send(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        witness: &ExecutionScopeWitness,
        refusal: &RetainedNoSendRefusal,
        current: impl Fn() -> bool,
    ) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        let source = self.observe_binding(host, owner, lease, project_runtime)?;
        let verified = self
            .store
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await?;
        let check = || {
            if current() {
                Ok(())
            } else {
                Err(RoutineStoreError::General(
                    "Scoped no-send source changed".into(),
                ))
            }
        };
        Ok(verified
            .record_scoped_no_send(self.scope.runtime, witness, &refusal.settlement, check)
            .await?)
    }

    /// The actual original Prepared handoff observes the current unprompted
    /// scope and the same Work, never a newly admitted lifecycle entry.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn verify_ready_prompt(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        automatic: Option<&MarkedAutomaticStart<'_>>,
    ) -> Result<(), RoutineBootRecoveryError> {
        if !matches!(self.turn, LocalRoutineTurn::Ready) || !self.connection.is_open() {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.verify_current_prompt_work(host, owner, lease, lifecycle, work)?;
        if let Some(automatic) = automatic
            && !automatic.verify_bound_action(&self.pool, &record).await?
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        if record.source_session_id.is_some() {
            self.require_link(&record, &self.catalog_session_id()?)?;
        }
        self.require_session_origin(host)?;
        self.observe_actionable_source(host, owner, lease, &record)?;
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn verify_current_prompt_work(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        lifecycle: &Lifecycle,
        work: &WorkLease,
    ) -> Result<(), RoutineBootRecoveryError> {
        let actual = host
            .observe_accepted_agent_work(lifecycle, owner, work, lease)
            .map_err(|_| RoutineBootRecoveryError::WrongScope)?;
        if actual.work_id() != self.accepted.work_id() || actual.work() != self.accepted.work() {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        host.validate_accepted_agent_work(lifecycle, owner, lease, &self.accepted)
            .map_err(|_| RoutineBootRecoveryError::WrongScope)
    }

    #[cfg(all(
        feature = "test-support",
        any(target_os = "macos", target_os = "linux", windows)
    ))]
    pub(crate) fn observe_link_wait_for_test(&mut self, notify: Arc<tokio::sync::Notify>) {
        assert!(matches!(self.turn, LocalRoutineTurn::Ready));
        assert!(self.link_wait_for_test.replace(notify).is_none());
    }

    /// Bind the actual canonical session before accepting the one prompt
    /// from this connection. No first-prompt time is fabricated at accept:
    /// only the exact terminal protocol receipt can confirm it was sent.
    pub async fn accept_prompt(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
    ) -> Result<String, RoutineBootRecoveryError> {
        self.accept_prompt_inner(
            host,
            owner,
            lease,
            project_runtime,
            parts,
            mark,
            hold,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
            None::<fn(RoutinePromptProducer) -> Result<(), AgentRuntimeError>>,
            async |_, _| Ok(()),
        )
        .await
    }

    /// Optional prepared producer observation at the one actual prompt
    /// admission. Its fallible synchronous callback runs before the
    /// provider task; it must not re-enter agent locks or perform I/O.
    pub async fn accept_prompt_observed(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        observe: impl FnOnce(RoutinePromptProducer) -> Result<(), AgentRuntimeError>,
    ) -> Result<String, RoutineBootRecoveryError> {
        self.accept_prompt_inner(
            host,
            owner,
            lease,
            project_runtime,
            parts,
            mark,
            hold,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
            Some(observe),
            async |_, _| Ok(()),
        )
        .await
    }

    /// Prepared current dispatch adds a final current-source/action
    /// observation after the actual canonical link writer has waited.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn accept_current_prompt_observed(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        parts: &[PromptPart],
        hold: Option<TurnHold>,
        custody: Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        observe: impl FnOnce(RoutinePromptProducer) -> Result<(), AgentRuntimeError>,
        recheck: impl AsyncFnOnce(
            &SqlitePool,
            &RoutineRunRecord,
        ) -> Result<(), RoutineBootRecoveryError>,
    ) -> Result<String, RoutineBootRecoveryError> {
        self.accept_prompt_inner(
            host,
            owner,
            lease,
            project_runtime,
            parts,
            None,
            hold,
            Some(custody),
            Some(observe),
            recheck,
        )
        .await
    }

    async fn accept_prompt_inner(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))] custody: Option<
            Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        >,
        observe: Option<impl FnOnce(RoutinePromptProducer) -> Result<(), AgentRuntimeError>>,
        recheck: impl AsyncFnOnce(
            &SqlitePool,
            &RoutineRunRecord,
        ) -> Result<(), RoutineBootRecoveryError>,
    ) -> Result<String, RoutineBootRecoveryError> {
        if !matches!(self.turn, LocalRoutineTurn::Ready) {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        if record.terminal_status.is_some() || record.first_prompt_at.is_some() {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        let catalog_id = self.catalog_session_id()?;
        // A fresh launch has not prompted yet; the general prompted-writer
        // observation is deliberately unavailable before acceptance. This
        // is the exact new session/lease returned by the prepared launch.
        // prompt_scoped verifies its actual canonical claim atomically.
        if !self.connection.is_open() {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        self.require_origin_before_prompt(host).await?;
        let linking = change_admitted_run(
            &self.pool,
            &self.scope.routine_run_id,
            self.scope.runtime,
            Utc::now(),
            RoutineRunChange::LinkSession {
                source_session_id: &self.session.session_id,
                agent_session_id: &catalog_id,
            },
        );
        #[cfg(not(feature = "test-support"))]
        let linked = linking.await?;
        #[cfg(feature = "test-support")]
        let linked = {
            // Observes only a Pending poll of the actual original link
            // transaction; no replacement, delay or proof injection.
            let mut linking = std::pin::pin!(linking);
            let mut notify = self.link_wait_for_test.take();
            std::future::poll_fn(|cx| {
                let polled = std::future::Future::poll(linking.as_mut(), cx);
                if polled.is_pending()
                    && let Some(notify) = notify.take()
                {
                    notify.notify_one();
                }
                polled
            })
            .await?
        };
        if linked != RoutineRunChangeResult::Applied {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &catalog_id)?;
        if record.terminal_status.is_some()
            || record.first_prompt_at.is_some()
            || !self.connection.is_open()
        {
            return Err(RoutineBootRecoveryError::UnboundExecution);
        }
        recheck(&self.pool, &record).await?;
        self.require_origin_before_prompt(host).await?;
        let (cwd, scope_id, generation) =
            self.observe_actionable_source(host, owner, lease, &record)?;
        // Once the actual acceptance is attempted nothing here retries
        // it. The runtime task itself owns one accepted turn.
        self.turn = LocalRoutineTurn::Consumed;
        let hold: TurnHold = Arc::new(ProtectedTurnHold {
            _hold: hold,
            _protection: self.protected.clone(),
        });
        let prompt = if let Some(observe) = observe {
            self.agents.prompt_scoped_once_observed(
                &self.connection,
                &self.session,
                parts,
                mark,
                Some(hold),
                |receipt| {
                    if !self.matches_producer_turn(receipt.turn(), &cwd, scope_id) {
                        return Err(AgentRuntimeError::WriterRequired);
                    }
                    let accepted = self
                        .accepted
                        .observe_routine_producer(&self.protected, lease, &self.scope, scope_id)
                        .filter(|observed| generation.matches(observed))
                        .ok_or(AgentRuntimeError::WriterRequired)?;
                    let producer = RoutinePromptProducer {
                        scope: self.scope.clone(),
                        scope_id,
                        work_id: self.accepted.work_id(),
                        generation: accepted,
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        native_root: receipt.native_root().cloned(),
                        turn: receipt.into_turn(),
                    };
                    observe(producer.clone())?;
                    // A fallible observing owner cannot retire the Work
                    // inside its callback and then admit the prompt.
                    if !self.protected.publish_producer(
                        self.accepted.agent_work_witness(),
                        lease,
                        producer,
                        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                        custody,
                    ) {
                        return Err(AgentRuntimeError::WriterRequired);
                    }
                    Ok(())
                },
            )
        } else {
            self.agents
                .prompt_scoped_once(&self.connection, &self.session, parts, mark, Some(hold))
        };
        let prompt = match prompt {
            Ok(prompt) => prompt,
            Err(rejection) => {
                let (error, proof) = rejection.into_parts();
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                let _ = proof;
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                if let Some(proof) = proof
                    && self
                        .retain_no_send(
                            proof,
                            record,
                            &cwd,
                            RoutineScopedNoSendReason::DispatchFailed,
                            &error.to_string(),
                            &catalog_id,
                        )
                        .is_ok()
                {
                    // A failed write retains only this immutable refusal
                    // for explicit settlement retry; never retry prompt.
                    self.settle_no_send_refusal(host, owner, lease, project_runtime)
                        .await?;
                }
                return Err(error.into());
            }
        };
        let turn_id = prompt.turn_id().to_owned();
        self.turn = LocalRoutineTurn::Accepted(prompt);
        Ok(turn_id)
    }

    /// Transfer only the accepted prompt's original receiver after the
    /// existing exact source/link check. The original execution keeps its
    /// accepted turn identity for independent live producer validation.
    pub(crate) async fn begin_terminal_wait(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<RoutineTerminalWait, RoutineBootRecoveryError> {
        if !matches!(self.turn, LocalRoutineTurn::Accepted(_)) {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        let catalog_id = self.catalog_session_id()?;
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &catalog_id)?;
        let LocalRoutineTurn::Accepted(prompt) =
            std::mem::replace(&mut self.turn, LocalRoutineTurn::Consumed)
        else {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        };
        self.turn = LocalRoutineTurn::AwaitingTerminal {
            turn_id: prompt.turn_id().to_owned(),
        };
        Ok(RoutineTerminalWait {
            prompt,
            protection: self.protected.clone(),
        })
    }

    /// Consume the exact original wait, not another execution's result.
    /// Revocation already occurred at observation, independently of this
    /// write and of whether the receiver yielded a definitive receipt.
    pub(crate) async fn complete_terminal_wait(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        observation: RoutineTerminalObservation,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        let LocalRoutineTurn::AwaitingTerminal { turn_id } = &self.turn else {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        };
        if !self.protected.same_generation(&observation.protection)
            || *turn_id != observation.turn_id
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let RoutineTerminalObservation {
            turn_id,
            observed_at,
            receipt,
            protection: _,
        } = observation;
        let Some(receipt) = receipt else {
            self.turn = LocalRoutineTurn::Consumed;
            return Ok(None);
        };
        // Retain the original receipt before any fallible store or source
        // check. A failed settlement may retry it, never another prompt.
        self.turn = LocalRoutineTurn::Received {
            turn_id,
            observed_at,
            receipt: Box::new(receipt),
        };
        self.settle_received_terminal(host, owner, lease, project_runtime)
            .await
    }

    /// Observe the exact accepted turn's opaque terminal receipt once.
    /// None means no definitive normal result, never a stopped/interrupted
    /// synthetic outcome. A verified protocol response proves the first
    /// prompt and can settle history while the scope fence remains. On a
    /// store failure retain the same receipt for explicit settlement-only
    /// retry under the same admission generation; no prompt is replayed.
    pub async fn observe_terminal(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        if matches!(self.turn, LocalRoutineTurn::Accepted(_)) {
            let observation = self
                .begin_terminal_wait(host, owner, lease, project_runtime)
                .await?
                .observe()
                .await;
            return self
                .complete_terminal_wait(host, owner, lease, project_runtime, observation)
                .await;
        }
        self.settle_received_terminal(host, owner, lease, project_runtime)
            .await
    }

    pub(crate) async fn settle_received_terminal(
        &mut self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        let LocalRoutineTurn::Received {
            turn_id,
            observed_at,
            receipt,
        } = &self.turn
        else {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        };
        let catalog_id = self.catalog_session_id()?;
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &catalog_id)?;
        let result = self
            .record_terminal_receipt(
                host,
                owner,
                lease,
                project_runtime,
                turn_id,
                *observed_at,
                receipt,
            )
            .await?;
        if matches!(
            result,
            None | Some(RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled)
        ) {
            self.turn = LocalRoutineTurn::Consumed;
        }
        Ok(result)
    }

    async fn record_terminal_receipt(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        turn_id: &str,
        observed_at: DateTime<Utc>,
        receipt: &ScopedTerminalReceipt,
    ) -> Result<Option<RoutineRunChangeResult>, RoutineBootRecoveryError> {
        let witness = self.scope_witness()?;
        if !receipt.is_for(&self.agents, &self.connection, &self.session, turn_id)
            || receipt.scope().observation() != witness.observation()
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let Some((outcome, detail)) = ordinary_receipt_outcome(receipt) else {
            return Ok(None);
        };
        let time = observed_at.to_rfc3339_opts(SecondsFormat::Secs, true);
        let expected_prompt =
            (receipt.origin() == ScopedTerminalOrigin::ProtocolResponse).then_some(time.as_str());
        let catalog_id = self.catalog_session_id()?;
        let mut record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &catalog_id)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(marker) = &self.discovery_marker {
            let current = || {
                self.observe_binding(host, owner, lease, project_runtime)
                    .is_ok()
                    && receipt.is_for(&self.agents, &self.connection, &self.session, turn_id)
                    && self
                        .scope_witness()
                        .is_ok_and(|scope| scope.observation() == receipt.scope().observation())
            };
            let result = owner
                .record_live_marked_protocol_outcome(
                    host,
                    lease,
                    project_runtime,
                    marker,
                    &record,
                    observed_at,
                    outcome,
                    detail,
                    &witness,
                    &current,
                )
                .await
                .map_err(|error| match error {
                    crate::local::RoutineDiscoveryError::Store(error) => {
                        RoutineBootRecoveryError::Store(error)
                    }
                    _ => RoutineBootRecoveryError::WrongScope,
                })?;
            if matches!(
                result,
                RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
            ) {
                let after = self
                    .verified_record(host, owner, lease, project_runtime)
                    .await?;
                self.require_link(&after, &catalog_id)?;
                if !current()
                    || !recorded_receipt_matches(&after, outcome, detail, &time, expected_prompt)
                {
                    return Ok(Some(RoutineRunChangeResult::InvalidTransition));
                }
            }
            return Ok(Some(result));
        }
        // Reuse a committed result only if it is the same actual receipt's
        // expected history, not another terminal path racing settlement.
        let settled = |record: &RoutineRunRecord| {
            if record.terminal_status.is_none() {
                None
            } else if recorded_receipt_matches(record, outcome, detail, &time, expected_prompt) {
                Some(RoutineRunChangeResult::Settled)
            } else {
                Some(RoutineRunChangeResult::InvalidTransition)
            }
        };
        if let Some(result) = settled(&record) {
            return Ok(Some(result));
        }
        if expected_prompt.is_some() && record.first_prompt_at.is_none() {
            let marker = change_admitted_run(
                &self.pool,
                &self.scope.routine_run_id,
                self.scope.runtime,
                observed_at,
                RoutineRunChange::FirstPrompt,
            )
            .await?;
            if !matches!(
                marker,
                RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
            ) {
                return Ok(Some(marker));
            }
            record = self
                .verified_record(host, owner, lease, project_runtime)
                .await?;
            self.require_link(&record, &catalog_id)?;
            if let Some(result) = settled(&record) {
                return Ok(Some(result));
            }
        }
        // The marker may have committed before a failed terminal write.
        // Match the same retained receipt observation exactly; pre-send
        // cancellation must never acquire such a marker at all.
        if record.first_prompt_at.as_deref() != expected_prompt {
            return Ok(Some(RoutineRunChangeResult::InvalidTransition));
        }
        let result = record_admitted_run_protocol_outcome(
            &self.pool,
            &self.scope.routine_run_id,
            self.scope.runtime,
            observed_at,
            outcome,
            &self.session.session_id,
            &catalog_id,
            Some(detail),
            receipt.scope(),
        )
        .await?;
        if result == RoutineRunChangeResult::Settled {
            let record = self
                .verified_record(host, owner, lease, project_runtime)
                .await?;
            self.require_link(&record, &catalog_id)?;
            return Ok(Some(
                settled(&record).unwrap_or(RoutineRunChangeResult::InvalidTransition),
            ));
        }
        Ok(Some(result))
    }

    /// After this execution's actual ordinary receipt has been durably
    /// settled, end only its original scoped connection. Closing a
    /// connection is not proof of process cessation; the existing release
    /// owner must independently observe that native scope's proof.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn close_confirmed_terminal_connection(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<(), RoutineBootRecoveryError> {
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &self.catalog_session_id()?)?;
        if !matches!(self.turn, LocalRoutineTurn::Consumed) || record.terminal_status.is_none() {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        self.agents
            .close_connection(self.connection.connection())
            .await?;
        Ok(())
    }

    /// Only the actual current retained process witness may release an
    /// already terminal scope. Root exit, EOF or lease/connection closure
    /// alone is not positive cessation evidence.
    pub async fn release_after_process_cessation(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
    ) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        let before = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        let witness = self.scope_witness()?;
        let Some(proof) = witness.confirmed_cessation() else {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        };
        let observed_at = Utc::now();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(marker) = &self.discovery_marker {
            // The marked path retains the original cache and marker
            // namespace across the checked row release and exact clearance.
            // Reobserve actual native generation/source/Work under both,
            // never call verified_record recursively while the key is held.
            let current = || {
                self.observe_binding(host, owner, lease, project_runtime)
                    .is_ok()
                    && self
                        .scope_witness()
                        .is_ok_and(|actual| actual.is_same_generation(&proof))
            };
            let result = owner
                .release_live_marked_acp_scope(
                    host,
                    lease,
                    project_runtime,
                    marker,
                    &before,
                    observed_at,
                    &witness,
                    &proof,
                    &current,
                    || {
                        if !current() {
                            return Err(crate::local::RoutineDiscoveryError::Unverified);
                        }
                        release_verified_scope_work(
                            &self.protected,
                            &self.scope,
                            witness.observation().id,
                        )
                        .map_err(crate::local::RoutineDiscoveryError::from)
                    },
                )
                .await
                .map_err(|error| match error {
                    crate::local::RoutineDiscoveryError::Source(error) => error,
                    crate::local::RoutineDiscoveryError::Store(error) => error.into(),
                    crate::local::RoutineDiscoveryError::Ownership(error) => error.into(),
                    _ => RoutineBootRecoveryError::WrongScope,
                })?;
            return Ok(result);
        }
        let result = release_admitted_scope_after_process_cessation(
            &self.pool,
            &self.scope.routine_run_id,
            self.scope.runtime,
            observed_at,
            &witness,
            &proof,
        )
        .await?;
        let released = match result {
            RoutineRunChangeResult::Applied => {
                Some(observed_at.to_rfc3339_opts(SecondsFormat::Secs, true))
            }
            RoutineRunChangeResult::Settled => before.scope_cessation_at.clone(),
            _ => return Ok(result),
        };
        if released.is_none() {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        let after = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        let expected = RoutineRunRecord {
            scope_cessation_at: released,
            ..before
        };
        if after != expected
            || after.has_unreleased_execution_scope()
            || after.terminal_status.is_none()
            || !self.scope_witness()?.is_same_generation(&proof)
        {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        release_verified_scope_work(&self.protected, &self.scope, witness.observation().id)?;
        Ok(result)
    }
}

/// The core owns settlement; this is only an exact readback comparison
/// when a store attempt may already have committed that receipt.
fn recorded_receipt_matches(
    record: &RoutineRunRecord,
    outcome: RoutineProtocolOutcome,
    detail: &str,
    time: &str,
    expected_prompt: Option<&str>,
) -> bool {
    let (status, reason) = match outcome {
        RoutineProtocolOutcome::Completed => (RoutineRunTerminalStatus::Done, None),
        RoutineProtocolOutcome::Cancelled | RoutineProtocolOutcome::CancelledBeforePrompt => (
            RoutineRunTerminalStatus::Stopped,
            Some(RoutineRunReasonCode::Cancelled),
        ),
        RoutineProtocolOutcome::TerminalAgentError => (
            RoutineRunTerminalStatus::Failed,
            Some(RoutineRunReasonCode::AgentError),
        ),
    };
    record.terminal_status == Some(status)
        && record.reason_code == reason
        && record.terminal_reason.as_deref() == Some(detail)
        && record.terminal_observed_at.as_deref() == Some(time)
        && record.updated_at == time
        && record.first_prompt_at.as_deref() == expected_prompt
        && record.session_status.is_none()
        && record.terminal_exit_code.is_none()
        && record.launch_refusal.is_none()
}

fn ordinary_receipt_outcome(
    receipt: &ScopedTerminalReceipt,
) -> Option<(RoutineProtocolOutcome, &'static str)> {
    use RoutineProtocolOutcome::*;
    match (receipt.origin(), receipt.outcome()) {
        (ScopedTerminalOrigin::CancelledBeforePrompt, StopReason::Cancelled) => Some((
            CancelledBeforePrompt,
            "ACP turn cancelled before prompt dispatch",
        )),
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::EndTurn) => {
            Some((Completed, "ACP turn ended: end_turn"))
        }
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::MaxTokens) => {
            Some((Completed, "ACP turn ended: max_tokens"))
        }
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::MaxTurnRequests) => {
            Some((Completed, "ACP turn ended: max_turn_requests"))
        }
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::Refusal) => {
            Some((Completed, "ACP turn ended: refusal"))
        }
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::Cancelled) => {
            Some((Cancelled, "ACP turn ended: cancelled"))
        }
        (ScopedTerminalOrigin::ProtocolResponse, StopReason::Error) => {
            Some((TerminalAgentError, "ACP turn ended: error"))
        }
        _ => None,
    }
}

/// Recover only a previously bound local run under a new physical owner.
/// This is a preparation API, not a scheduler, dispatch or admission entry.
pub async fn recover_run_after_local_boot(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_runtime: &ProjectRuntime,
    scope: &RoutineBootScope,
) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
    recover_with_observation(
        host,
        owner,
        lease,
        project_runtime,
        scope,
        observe_local_boot_session(host)?,
        Utc::now(),
    )
    .await
}

async fn recover_with_observation(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_runtime: &ProjectRuntime,
    scope: &RoutineBootScope,
    observation: LocalBootObservation,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
    let (source, binding) = resolve_physical_source(host, owner, lease, scope)?;
    require_old_owner_ended(owner, scope)?;
    // Use the same per-owner pool and initializer lock. No creating,
    // rebuilding or quarantining an absent or damaged store for recovery.
    let pool = project_runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await?;
    // Re-resolve around the read, while the exact physical lease is
    // still held. Never adopt a replacement pool or infer a result from
    // an absent run. Core re-reads the binding in the write transaction.
    let observe = || -> Result<ResolvedRoutineOwner, RoutineBootRecoveryError> {
        let (current, current_binding) = resolve_physical_source(host, owner, lease, scope)?;
        if source.index_key != current.index_key || binding != current_binding || pool.is_closed() {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        require_old_owner_ended(owner, scope)?;
        Ok(current)
    };
    observe()?;
    let record = read_run_by_id(&pool, &scope.routine_run_id).await?;
    let current = observe()?;
    project_runtime
        .routines()
        .reopen_current_verified(&current.index_key, &current.space_path)
        .await?;
    observe()?;
    if record
        .as_ref()
        .is_some_and(|record| record.terminal_status.is_some() && record.execution_scope.is_some())
    {
        Ok(release_admitted_scope_after_boot(
            &pool,
            scope,
            &binding,
            Some(observation),
            observed_at,
        )
        .await?)
    } else {
        Ok(
            recover_admitted_run_after_boot(&pool, scope, &binding, Some(observation), observed_at)
                .await?,
        )
    }
}

fn require_old_owner_ended(
    owner: &LocalOwner,
    scope: &RoutineBootScope,
) -> Result<(), RoutineBootRecoveryError> {
    if owner.instance_alive(scope.runtime.instance_id)? {
        return Err(RoutineBootRecoveryError::OldOwnerLive);
    }
    Ok(())
}

fn resolve_physical_source(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
) -> Result<(ResolvedRoutineOwner, RoutinePhysicalBootBinding), RoutineBootRecoveryError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        resolve_registered_routine_source(
            host,
            owner,
            lease,
            &scope.project_id,
            scope.runtime.machine_id,
            &scope.owner,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (host, owner, lease, scope);
        Err(BootSessionReadError::UnsupportedPlatform.into())
    }
}

/// Resolve the existing operational store of a registered physical Space.
/// Neither a historic run nor a discovery marker is authority to reopen a
/// removed/retargeted source.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn resolve_registered_routine_source(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_id: &str,
    machine_id: uuid::Uuid,
    descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
) -> Result<(ResolvedRoutineOwner, RoutinePhysicalBootBinding), RoutineBootRecoveryError> {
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
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    let [installation, ownership, project, space] =
        owner.physical_project_keys(host, lease, &source.project_path, &source.space_path)?;
    let binding = RoutinePhysicalBootBinding::new(installation, ownership, project, space)
        .ok_or(RoutineBootRecoveryError::WrongScope)?;
    Ok((source, binding))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    #[test]
    fn unverified_platform_has_no_observation() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        assert!(matches!(
            observe_local_boot_session(&host),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn native_windows_uptime_observation_reads_current_host() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        assert!(observe_local_boot_session(&host).is_ok());
        assert!(observe_local_boot_session(&host).is_ok());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires native access to the read-only host kernel boot identity"]
    fn native_boot_session_is_readable_and_stable_across_reads() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        let before = observe_local_boot_session(&host).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let after = observe_local_boot_session(&host).unwrap();
        assert_eq!(before, after);
        let direct_boot = read_native_boot_session().unwrap();
        #[cfg(target_os = "macos")]
        let direct = {
            assert_eq!(direct_boot.platform(), NativeBootPlatform::Macos);
            LocalBootObservation::from_macos_read(
                host.identity().machine.id,
                direct_boot.kernel_uuid().unwrap(),
            )
        };
        #[cfg(target_os = "linux")]
        let direct = {
            assert_eq!(direct_boot.platform(), NativeBootPlatform::Linux);
            LocalBootObservation::from_linux_read(
                host.identity().machine.id,
                direct_boot.kernel_uuid().unwrap(),
            )
        };
        assert_eq!(Some(after), direct);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "boot_recovery_tests.rs"]
mod boot_recovery_tests;
