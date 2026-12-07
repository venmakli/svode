//! Trusted boot-session observation on the local host, not a bridge operation.

use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::SqlitePool;
use svode_agents::{
    AcpLaunch, AgentRuntime, AgentRuntimeError, ConnectionLease, LaunchRefused, LaunchValues,
    ScopedPrompt, ScopedTerminalOrigin, ScopedTerminalReceipt,
    host::sessions::AgentSessionHost,
    identity::SessionKey,
    prompt::PromptPart,
    status::StopReason,
    turns::{TurnHold, TurnMark},
};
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
    identity::{ProjectAddressError, RuntimeHost},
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
        NativeBootPlatform::Macos => {
            LocalBootObservation::from_macos_read(machine, boot.kernel_uuid())
        }
        NativeBootPlatform::Linux => {
            LocalBootObservation::from_linux_read(machine, boot.kernel_uuid())
        }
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

    /// The caller owns admission, lifecycle/holds and launch resolution
    /// (subsequent slices). This method prepares the actual single
    /// AgentSessionHost connection of the verified local run; it is not a
    /// dispatcher, does not send a prompt and is not routed over R2.
    pub async fn start(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
    ) -> Result<StartedLocalRoutineExecution, LaunchRefused> {
        self.start_with_reader(
            host,
            owner,
            lease,
            project_runtime,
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
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
        read_boot: impl Fn() -> Result<LocalBootObservation, BootSessionReadError>,
    ) -> Result<StartedLocalRoutineExecution, LaunchRefused> {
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
        let observe = || -> Result<_, RoutineBootRecoveryError> {
            if !lease.matches_generation(&lease_generation) {
                return Err(RoutineBootRecoveryError::WrongScope);
            }
            let current = prepare_with_observation(host, owner, lease, &scope, read_boot()?)?;
            if current != boot {
                return Err(RoutineBootRecoveryError::WrongScope);
            }
            let (source, _) = resolve_physical_source(host, owner, lease, &scope)?;
            Ok(source)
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
        // Recheck physical ownership under the same lease after preparing
        // the OS scope; then make the scope binding crash-durable before
        // the common process owner can release its gate.
        let bind_scope = &scope;
        let bind_boot = &boot;
        let bind_cwd = &cwd;
        let bind_source = &source;
        let bind_pool = &pool;
        let bind = |witness: ExecutionScopeWitness| async move {
            let current = observe().map_err(|error| refuse(error).error)?;
            if bind_source.index_key != current.index_key
                || std::fs::canonicalize(bind_cwd).ok().as_ref() != Some(bind_cwd)
                || same_file::Handle::from_path(bind_cwd).ok().as_ref() != Some(&launch_folder)
            {
                return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
            }
            project_runtime
                .routines()
                .reopen_current_verified(&current.index_key, &current.space_path)
                .await
                .map_err(|error| refuse(error.into()).error)?;
            let current = observe().map_err(|error| refuse(error).error)?;
            if bind_pool.is_closed()
                || bind_source.index_key != current.index_key
                || std::fs::canonicalize(bind_cwd).ok().as_ref() != Some(bind_cwd)
                || same_file::Handle::from_path(bind_cwd).ok().as_ref() != Some(&launch_folder)
            {
                return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
            }
            let result = bind_admitted_execution_scope(bind_pool, bind_scope, bind_boot, &witness)
                .await
                .map_err(|error| refuse(error.into()).error)?;
            if result != RoutineRunChangeResult::Applied {
                return Err(refuse(RoutineBootRecoveryError::UnboundExecution).error);
            }
            Ok(())
        };
        let (session, connection) = agents
            .launch_prepared_session(&scope.launch_id, launch, &cwd, values, plan, bind)
            .await?;
        Ok(StartedLocalRoutineExecution {
            scope,
            boot,
            lease_generation,
            store: project_runtime.routines().clone(),
            key: source.index_key,
            pool,
            agents: agents.runtime().clone(),
            session,
            connection,
            turn: LocalRoutineTurn::Ready,
        })
    }
}

/// The one actual scoped connection already started for this admitted run.
/// The existing ConnectionLease is carried forward, not reacquired. This
/// object is not a lifecycle/Work owner and creates no dispatch authority.
pub struct StartedLocalRoutineExecution {
    scope: RoutineBootScope,
    boot: RoutineBootWitness,
    // Weak generation only: never extend/replace the accepting claim.
    lease_generation: ProjectLeaseWitness,
    store: Arc<RoutineStoreState>,
    key: IndexKey,
    pool: SqlitePool,
    agents: AgentRuntime,
    session: SessionKey,
    connection: ConnectionLease,
    turn: LocalRoutineTurn,
}

enum LocalRoutineTurn {
    Ready,
    Accepted(ScopedPrompt),
    Received {
        turn_id: String,
        observed_at: DateTime<Utc>,
        receipt: Box<ScopedTerminalReceipt>,
    },
    Consumed,
}

impl StartedLocalRoutineExecution {
    pub fn session(&self) -> &SessionKey {
        &self.session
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
            || self.pool.is_closed()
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
        if source.index_key != self.key || boot != self.boot {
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
        if record.routine_run_id != self.scope.routine_run_id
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
        let linked = change_admitted_run(
            &self.pool,
            &self.scope.routine_run_id,
            self.scope.runtime,
            Utc::now(),
            RoutineRunChange::LinkSession {
                source_session_id: &self.session.session_id,
                agent_session_id: &catalog_id,
            },
        )
        .await?;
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
        // Once the actual acceptance is attempted nothing here retries
        // it. The runtime task itself owns one accepted turn.
        self.turn = LocalRoutineTurn::Consumed;
        let prompt =
            self.agents
                .prompt_scoped(&self.connection, &self.session, parts, mark, hold)?;
        let turn_id = prompt.turn_id().to_owned();
        self.turn = LocalRoutineTurn::Accepted(prompt);
        Ok(turn_id)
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
        if !matches!(
            self.turn,
            LocalRoutineTurn::Accepted(_) | LocalRoutineTurn::Received { .. }
        ) {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        }
        let catalog_id = self.catalog_session_id()?;
        let record = self
            .verified_record(host, owner, lease, project_runtime)
            .await?;
        self.require_link(&record, &catalog_id)?;
        if matches!(self.turn, LocalRoutineTurn::Accepted(_)) {
            let LocalRoutineTurn::Accepted(prompt) =
                std::mem::replace(&mut self.turn, LocalRoutineTurn::Consumed)
            else {
                return Err(RoutineBootRecoveryError::TurnUnavailable);
            };
            let turn_id = prompt.turn_id().to_owned();
            let Some(receipt) = prompt.terminal().await else {
                return Ok(None);
            };
            self.turn = LocalRoutineTurn::Received {
                turn_id,
                // Time the host observed the exact response, not a
                // fabricated earlier wall-clock prompt-send timestamp.
                observed_at: Utc::now(),
                receipt: Box::new(receipt),
            };
        }
        let LocalRoutineTurn::Received {
            turn_id,
            observed_at,
            receipt,
        } = &self.turn
        else {
            return Err(RoutineBootRecoveryError::TurnUnavailable);
        };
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
        self.verified_record(host, owner, lease, project_runtime)
            .await?;
        let witness = self.scope_witness()?;
        let Some(proof) = witness.confirmed_cessation() else {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        };
        Ok(release_admitted_scope_after_process_cessation(
            &self.pool,
            &self.scope.routine_run_id,
            self.scope.runtime,
            Utc::now(),
            &witness,
            &proof,
        )
        .await?)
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use crate::identity::ProjectAddress;
        use svode_core::routines::{
            model::{RoutineOwnerInputKind, RoutineOwnerKind},
            service::resolve_owner,
        };
        let address = ProjectAddress {
            machine_id: scope.runtime.machine_id,
            project_id: scope.project_id.clone(),
        };
        let space_id = &scope.owner.space_id;
        let space =
            host.resolve_space(&address, (space_id != "root").then_some(space_id.as_str()))?;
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
        if scope.owner.kind != RoutineOwnerKind::Collection && source.descriptor != scope.owner {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let [installation, ownership, project, space] =
            owner.physical_project_keys(host, lease, &source.project_path, &source.space_path)?;
        let binding = RoutinePhysicalBootBinding::new(installation, ownership, project, space)
            .ok_or(RoutineBootRecoveryError::WrongScope)?;
        Ok((source, binding))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (host, owner, lease, scope);
        Err(BootSessionReadError::UnsupportedPlatform.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unverified_platform_has_no_observation() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        assert!(matches!(
            observe_local_boot_session(&host),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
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
                direct_boot.kernel_uuid(),
            )
        };
        #[cfg(target_os = "linux")]
        let direct = {
            assert_eq!(direct_boot.platform(), NativeBootPlatform::Linux);
            LocalBootObservation::from_linux_read(
                host.identity().machine.id,
                direct_boot.kernel_uuid(),
            )
        };
        assert_eq!(Some(after), direct);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "boot_recovery_tests.rs"]
mod boot_recovery_tests;
