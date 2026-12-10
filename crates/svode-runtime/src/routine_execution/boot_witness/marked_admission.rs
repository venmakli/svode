//! Prepared marked manual/automatic admission before any launch effect. The
//! original Work's protection covers both the marker and the row commit.

use super::*;
use crate::{
    identity::AcceptedHostWorkWitness,
    local::{
        MarkedRemoteResolution, RoutineDiscoveryError, RoutineDiscoveryIntent,
        RoutineDiscoveryMarker,
    },
};
use svode_core::routines::{
    automatic_admission::{
        AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination, MarkedRemoteAction,
        PrepareRemoteResult,
    },
    model::{RoutineExecutionTrigger, RoutineRunInitiator},
    operational::{NewAdmittedRoutineRun, RoutineRunAdmitResult, validate_admission},
    store_state::{DatabaseIncarnation, MarkedRoutineAdmission, MarkedRoutineAdmitResult},
};

use svode_core::git::{
    GitError,
    access::{
        ACCESS_STORE_FILE, PreparedRoutineRepository, RepositoryAccessReason,
        RepositoryAccessSnapshot, RepositoryAccessState,
    },
    cli::GitCli,
};

#[derive(Debug, thiserror::Error)]
pub enum PreparedRoutineAdmissionError {
    #[error(transparent)]
    Source(#[from] RoutineBootRecoveryError),
    #[error(transparent)]
    Discovery(#[from] RoutineDiscoveryError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error(transparent)]
    Git(#[from] GitError),
}

/// This is an internal prepared admission result, not a new product
/// outcome. A refusal still carries the existing core result.
pub enum PreparedManualAdmissionResult {
    ClearancePending {
        record: Box<RoutineRunRecord>,
        never_started_cleared: bool,
    },
    Admitted(Box<AdmittedPreparedRoutineExecution<'static>>),
    Refused {
        result: Box<RoutineRunAdmitResult>,
        never_started_cleared: bool,
    },
}

/// Automatic outcomes keep the existing local claim/coordination result.
pub enum PreparedAutomaticAdmissionResult<'a> {
    ClearancePending {
        record: Box<RoutineRunRecord>,
        never_started_cleared: bool,
    },
    Admitted(Box<AdmittedPreparedRoutineExecution<'a>>),
    Refused {
        result: AutomaticAdmitResult,
        never_started_cleared: bool,
    },
}

/// Remote preparation/refusal is distinct from a conclusive direct lost
/// CAS. Only the latter has an actual resolved-loss clearance receipt.
#[derive(Debug)]
pub enum PreparedRemoteRefusal {
    ClearancePending(Box<RoutineRunRecord>),
    Prepare(PrepareRemoteResult),
    ResolvedLoss,
    Unresolved(RepositoryAccessReason),
}

pub enum PreparedRemoteAdmissionResult<'a> {
    Admitted(Box<AdmittedPreparedRoutineExecution<'a>>),
    Refused {
        result: PreparedRemoteRefusal,
        never_started_cleared: bool,
    },
}

/// Additional exact selection evidence for the guarded current dispatcher.
/// The existing marked owner checks it without acquiring another source or
/// holding the neutral store read lock.
struct CurrentRoutineSelection<'a> {
    database: DatabaseIncarnation,
    still_current: &'a (dyn Fn() -> bool + Sync),
    automatic: Option<(&'a AutomaticAdmission, &'a std::path::Path)>,
}

struct SelectedLocalRepository<'a> {
    access: &'a RepositoryAccessState,
    cli: &'a GitCli,
    snapshot: Box<RepositoryAccessSnapshot>,
}

enum PreparedAdmissionKind<'a> {
    Manual,
    LocalAutomatic {
        repository_id: String,
        coordination: AutomaticCoordination,
        expires_at: DateTime<Utc>,
        current_repository: Option<SelectedLocalRepository<'a>>,
    },
    RemoteAutomatic {
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: Box<RepositoryAccessSnapshot>,
        coordination: AutomaticCoordination,
    },
}

enum PreparedMarkedResult<'a> {
    Admitted(Box<AdmittedPreparedRoutineExecution<'a>>),
    Refused {
        result: PreparedRefusal,
        never_started_cleared: bool,
    },
}

enum PreparedRefusal {
    Ordinary(Box<MarkedRoutineAdmitResult>),
    Remote(PreparedRemoteRefusal),
}

enum AdmissionPlan<'a> {
    Manual,
    Local {
        automatic: Box<(AutomaticAdmission, DateTime<Utc>)>,
        repository: Option<Box<PreparedRoutineRepository<'a>>>,
    },
    Remote {
        request: Box<AutomaticAdmission>,
        repository: Box<PreparedRoutineRepository<'a>>,
    },
}

pub(crate) enum MarkedAutomaticStart<'a> {
    Local {
        automatic: Box<(AutomaticAdmission, DateTime<Utc>)>,
        repository: Option<Box<PreparedRoutineRepository<'a>>>,
    },
    Remote {
        action: Box<MarkedRemoteAction>,
        repository: Box<PreparedRoutineRepository<'a>>,
    },
}

impl MarkedAutomaticStart<'_> {
    pub(crate) async fn verify_bound_action(
        &self,
        pool: &SqlitePool,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        Ok(match self {
            Self::Local { automatic, repository } => repository.is_some()
                && self.verify_repository().await
                && svode_core::routines::automatic_admission::verify_scoped_marked_local_automatic_action(
                    pool, &automatic.0, automatic.1, record,
                ).await?,
            Self::Remote { action, .. } => self.verify_repository().await
                && action.verify_scoped_action(pool, record).await?,
        })
    }

    pub(super) async fn verify_repository(&self) -> bool {
        match self {
            Self::Local { repository, .. } => match repository {
                None => true,
                Some(repository) => repository.verify_current(None).await.unwrap_or(false),
            },
            Self::Remote { action, repository } => {
                action.verify_repository(repository).await.unwrap_or(false)
            }
        }
    }
}

/// Only the actual committed Admitted result constructs this one-shot
/// handoff to the existing scoped start. It cannot be replayed from a row.
pub struct AdmittedPreparedRoutineExecution<'a> {
    prepared: PreparedLocalRoutineExecution,
    start: MarkedStart<'a>,
}

pub(super) struct MarkedStart<'a> {
    pub(super) marker: RoutineDiscoveryMarker,
    pub(super) accepted: AcceptedHostWorkWitness,
    pub(super) protection: RoutineWorkProtection,
    pub(super) record: RoutineRunRecord,
    store: Arc<RoutineStoreState>,
    pub(super) automatic: Option<MarkedAutomaticStart<'a>>,
}

impl MarkedStart<'_> {
    pub(super) async fn verify_marker(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
    ) -> Result<(), RoutineDiscoveryError> {
        if !Arc::ptr_eq(&self.store, runtime.routines()) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        owner
            .verify_routine_discovery(host, lease, runtime, &self.marker)
            .await?;
        if let Some(automatic) = &self.automatic
            && !automatic.verify_repository().await
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        owner
            .verify_routine_discovery(host, lease, runtime, &self.marker)
            .await
    }
}

impl<'a> AdmittedPreparedRoutineExecution<'a> {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.start.record
    }

    /// Existing actual retained marker/Work of an isolated post-verified
    /// fixture. No live scope proof or production handoff is manufactured.
    #[cfg(test)]
    pub(super) fn marker_work_for_test(&self) -> (&RoutineDiscoveryMarker, &RoutineWorkProtection) {
        (&self.start.marker, &self.start.protection)
    }

    /// Shared isolated fixture: persist the facts after a terminal row
    /// observation / release, not native process or cessation authority.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn seed_post_verified_terminal_for_test(
        &self,
        pool: &SqlitePool,
        time: &str,
        released: bool,
    ) -> RoutineRunRecord {
        use svode_core::process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation};
        let scope_id = self
            .record()
            .admission
            .as_ref()
            .unwrap()
            .execution_scope_id
            .unwrap();
        // Persisted fixture scope data only, never a process witness.
        #[cfg(target_os = "macos")]
        let kind = ExecutionScopeKind::UnixBootOnly;
        #[cfg(windows)]
        let kind = ExecutionScopeKind::WindowsJob;
        #[cfg(target_os = "linux")]
        let kind: ExecutionScopeKind = {
            let unit = format!("svode-execution-{}.scope", scope_id.simple());
            serde_json::from_value(serde_json::json!({
                "kind": "linux_systemd",
                "unit": unit,
                "invocation": uuid::Uuid::new_v4().simple().to_string(),
                "controlGroup": format!("/user.scope/{unit}"),
            }))
            .unwrap()
        };
        let observation = ExecutionScopeObservation { id: scope_id, kind };
        assert!(observation.valid());
        sqlx::query("UPDATE routine_runs SET execution_scope_json=?,terminal_status='done',terminal_reason='original receipt',terminal_observed_at=?,updated_at=?,session_status=NULL,scope_cessation_at=? WHERE routine_run_id=?")
            .bind(serde_json::to_string(&observation).unwrap())
            .bind(time).bind(time).bind(released.then_some(time))
            .bind(&self.start.record.routine_run_id).execute(pool).await.unwrap();
        let row = read_run_by_id(pool, &self.start.record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.scope_cessation_at.is_some(), released);
        row
    }

    /// Isolated elected-server fixture: begin after the fixture has
    /// persisted a released exact row, run the existing marker clearance
    /// and interrupt the final Work handoff. No native proof is minted.
    #[cfg(feature = "test-support")]
    pub async fn interrupt_released_clearance_for_test(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        released: &RoutineRunRecord,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        let current = || {
            self.start
                .protection
                .matches(lease, &self.prepared.scope, self.prepared.plan.id())
                && recheck_prepared_source(
                    host,
                    owner,
                    lease,
                    runtime,
                    &self.prepared.scope,
                    &self.prepared.boot,
                    &self.prepared.lease_generation,
                    || observe_local_boot_session(host),
                )
                .is_ok()
                && Arc::ptr_eq(&self.start.store, runtime.routines())
        };
        owner
            .clear_live_released_scope_for_test(
                host,
                lease,
                runtime,
                &self.start.marker,
                released,
                current,
                || Err(RoutineDiscoveryError::Unverified),
            )
            .await
    }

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
        self.start_retaining_automatic(
            host,
            owner,
            lease,
            project_runtime,
            lifecycle,
            work,
            agents,
            launch,
            values,
        )
        .await
        .map(|(execution, _)| execution)
    }

    pub(crate) async fn start_retaining_automatic(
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
    ) -> Result<
        (
            StartedLocalRoutineExecution,
            Option<MarkedAutomaticStart<'a>>,
        ),
        LaunchRefused,
    > {
        self.prepared
            .start_with_admission(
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
                PreparedStart::Marked(Box::new(self.start)),
            )
            .await
            .map(|handoff| (handoff.execution, handoff.automatic))
    }
}

/// Constructed after the same accepting host observed definite refusal
/// and removed the exact marker with directory durability. Never created
/// from an arbitrary absent-row read, timeout or launch refusal.
pub(crate) struct VerifiedNeverStartedRoutine<'a> {
    protection: &'a RoutineWorkProtection,
    scope: &'a RoutineBootScope,
    scope_id: uuid::Uuid,
}

impl VerifiedNeverStartedRoutine<'_> {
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

impl PreparedLocalRoutineExecution {
    /// Isolated elected-server fixture: stop before or immediately after
    /// the actual marker attempt. Reuse the existing original Work owner
    /// and native namespace writer; no row, launch or clearance receipt.
    #[cfg(feature = "test-support")]
    pub async fn retain_marker_contender_for_test(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        intent: &RoutineDiscoveryIntent,
        attempt_marker: bool,
    ) -> Result<(), PreparedRoutineAdmissionError> {
        let wrong = || RoutineBootRecoveryError::WrongScope;
        if run.routine_run_id != self.scope.routine_run_id
            || run.routine_id != self.scope.routine_id
            || run.launch_id != Some(self.scope.launch_id.as_str())
        {
            return Err(wrong().into());
        }
        let mut admission = run.admission.clone();
        self.bind_initial_admission(&mut admission)?;
        let run = NewAdmittedRoutineRun {
            admission: &admission,
            ..run
        };
        validate_admission(&run)?;
        let source = recheck_prepared_source(
            host,
            owner,
            lease,
            runtime,
            &self.scope,
            &self.boot,
            &self.lease_generation,
            || observe_local_boot_session(host),
        )?;
        let database = runtime
            .routines()
            .observe_verified_incarnation(&source.index_key, &source.space_path)
            .await?;
        let accepted = host
            .observe_accepted_agent_work(lifecycle, owner, work, lease)
            .map_err(|_| wrong())?;
        let protection = lifecycle
            .protect_marked_routine_work(
                work,
                accepted.project(),
                accepted.work(),
                lease,
                &source.project_path,
                &self.scope,
                self.plan.id(),
                intent.id(),
            )
            .ok_or_else(wrong)?;
        if attempt_marker {
            owner
                .prepare_routine_discovery_at_incarnation(
                    host,
                    lease,
                    runtime,
                    intent,
                    &run,
                    database,
                    &protection,
                )
                .await?;
        }
        Ok(())
    }

    /// Consume an explicit already resolved manual intent. The boot and
    /// scope are bound here before the original accepted Work is protected,
    /// then the durable marker precedes the existing core admission.
    pub async fn admit_manual(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
    ) -> Result<PreparedManualAdmissionResult, PreparedRoutineAdmissionError> {
        self.admit_manual_with_selection(host, owner, lease, runtime, lifecycle, work, run, None)
            .await
    }

    /// Bind the same marked manual writer to the exact DB and definition
    /// selected by the accepting current dispatcher. The check remains
    /// active across the actual store and namespace waits.
    pub(crate) async fn admit_current_manual(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        database: DatabaseIncarnation,
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedManualAdmissionResult, PreparedRoutineAdmissionError> {
        self.admit_manual_with_selection(
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            run,
            Some(CurrentRoutineSelection {
                database,
                still_current,
                automatic: None,
            }),
        )
        .await
    }

    async fn admit_manual_with_selection(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        selection: Option<CurrentRoutineSelection<'_>>,
    ) -> Result<PreparedManualAdmissionResult, PreparedRoutineAdmissionError> {
        match self
            .admit_marked(
                host,
                owner,
                lease,
                runtime,
                lifecycle,
                work,
                run,
                PreparedAdmissionKind::Manual,
                selection,
            )
            .await?
        {
            PreparedMarkedResult::Admitted(execution) => {
                Ok(PreparedManualAdmissionResult::Admitted(execution))
            }
            PreparedMarkedResult::Refused {
                result,
                never_started_cleared,
            } => {
                let PreparedRefusal::Ordinary(result) = result else {
                    return Err(RoutineBootRecoveryError::WrongScope.into());
                };
                match *result {
                    MarkedRoutineAdmitResult::Manual(result) => {
                        Ok(PreparedManualAdmissionResult::Refused {
                            result,
                            never_started_cleared,
                        })
                    }
                    MarkedRoutineAdmitResult::ClearancePending(record) => {
                        Ok(PreparedManualAdmissionResult::ClearancePending {
                            record,
                            never_started_cleared,
                        })
                    }
                    _ => Err(RoutineBootRecoveryError::WrongScope.into()),
                }
            }
        }
    }

    /// Consume an exact already-resolved local automatic schedule/event
    /// run_agent intent. The immutable automatic request is constructed
    /// only after the original boot witness and scope are attached.
    pub async fn admit_local_automatic(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        repository_id: &str,
        coordination: AutomaticCoordination,
        expires_at: DateTime<Utc>,
    ) -> Result<PreparedAutomaticAdmissionResult<'static>, PreparedRoutineAdmissionError> {
        self.admit_local_automatic_with_selection(
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            run,
            repository_id,
            coordination,
            expires_at,
            None,
            None,
        )
        .await
    }

    /// The elected dispatcher's original exact locked automatic selection
    /// enters the same marked local admission and one-use action permit.
    pub(crate) async fn admit_current_local_automatic<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        intent: &AutomaticAdmission,
        repository: &std::path::Path,
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: &RepositoryAccessSnapshot,
        database: DatabaseIncarnation,
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedAutomaticAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        let run = intent.run()?;
        let expires_at = svode_core::routines::automatic_admission::local_automatic_lease_expiry(
            run.accepted_at,
        );
        self.admit_local_automatic_with_selection(
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            run,
            intent.repository_id(),
            intent.coordination().clone(),
            expires_at,
            Some(SelectedLocalRepository {
                access,
                cli,
                snapshot: Box::new(snapshot.clone()),
            }),
            Some(CurrentRoutineSelection {
                database,
                still_current,
                automatic: Some((intent, repository)),
            }),
        )
        .await
    }

    async fn admit_local_automatic_with_selection<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        repository_id: &str,
        coordination: AutomaticCoordination,
        expires_at: DateTime<Utc>,
        current_repository: Option<SelectedLocalRepository<'a>>,
        selection: Option<CurrentRoutineSelection<'_>>,
    ) -> Result<PreparedAutomaticAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        match self
            .admit_marked(
                host,
                owner,
                lease,
                runtime,
                lifecycle,
                work,
                run,
                PreparedAdmissionKind::LocalAutomatic {
                    repository_id: repository_id.to_owned(),
                    coordination,
                    expires_at,
                    current_repository,
                },
                selection,
            )
            .await?
        {
            PreparedMarkedResult::Admitted(execution) => {
                Ok(PreparedAutomaticAdmissionResult::Admitted(execution))
            }
            PreparedMarkedResult::Refused {
                result,
                never_started_cleared,
            } => {
                let PreparedRefusal::Ordinary(result) = result else {
                    return Err(RoutineBootRecoveryError::WrongScope.into());
                };
                match *result {
                    MarkedRoutineAdmitResult::LocalAutomatic(result) => {
                        Ok(PreparedAutomaticAdmissionResult::Refused {
                            result,
                            never_started_cleared,
                        })
                    }
                    MarkedRoutineAdmitResult::ClearancePending(record) => {
                        Ok(PreparedAutomaticAdmissionResult::ClearancePending {
                            record,
                            never_started_cleared,
                        })
                    }
                    _ => Err(RoutineBootRecoveryError::WrongScope.into()),
                }
            }
        }
    }

    /// Actual prepared remote ACP admission of the same accepted Work and
    /// physical registered source. Borrow the existing access/Git owner
    /// through the original one-shot scoped launch; no callback submits CAS.
    pub async fn admit_remote_automatic<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: &RepositoryAccessSnapshot,
        coordination: AutomaticCoordination,
    ) -> Result<PreparedRemoteAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        self.admit_remote_automatic_with_selection(
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            run,
            access,
            cli,
            snapshot,
            coordination,
            None,
        )
        .await
    }

    /// Use the existing actual remote owner, but do not let its fresh
    /// observation substitute a different repository or coordination
    /// intent for the original current selection.
    pub(crate) async fn admit_current_remote_automatic<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        intent: &AutomaticAdmission,
        repository: &std::path::Path,
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: &RepositoryAccessSnapshot,
        database: DatabaseIncarnation,
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Result<PreparedRemoteAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        self.admit_remote_automatic_with_selection(
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            intent.run()?,
            access,
            cli,
            snapshot,
            intent.coordination().clone(),
            Some(CurrentRoutineSelection {
                database,
                still_current,
                automatic: Some((intent, repository)),
            }),
        )
        .await
    }

    async fn admit_remote_automatic_with_selection<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: &RepositoryAccessSnapshot,
        coordination: AutomaticCoordination,
        selection: Option<CurrentRoutineSelection<'_>>,
    ) -> Result<PreparedRemoteAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        match self
            .admit_marked(
                host,
                owner,
                lease,
                runtime,
                lifecycle,
                work,
                run,
                PreparedAdmissionKind::RemoteAutomatic {
                    access,
                    cli,
                    snapshot: Box::new(snapshot.clone()),
                    coordination,
                },
                selection,
            )
            .await?
        {
            PreparedMarkedResult::Admitted(execution) => {
                Ok(PreparedRemoteAdmissionResult::Admitted(execution))
            }
            PreparedMarkedResult::Refused {
                result: PreparedRefusal::Remote(result),
                never_started_cleared,
            } => Ok(PreparedRemoteAdmissionResult::Refused {
                result,
                never_started_cleared,
            }),
            _ => Err(RoutineBootRecoveryError::WrongScope.into()),
        }
    }

    async fn admit_marked<'a>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        kind: PreparedAdmissionKind<'a>,
        selection: Option<CurrentRoutineSelection<'_>>,
    ) -> Result<PreparedMarkedResult<'a>, PreparedRoutineAdmissionError> {
        let wrong = || RoutineBootRecoveryError::WrongScope;
        let selected = || {
            selection
                .as_ref()
                .is_none_or(|selected| (selected.still_current)())
        };
        let valid_trigger = match &kind {
            PreparedAdmissionKind::Manual => {
                matches!(run.admission.trigger, RoutineExecutionTrigger::Manual)
                    && matches!(
                        run.admission.initiator,
                        RoutineRunInitiator::Explicit { .. }
                    )
            }
            PreparedAdmissionKind::LocalAutomatic { .. }
            | PreparedAdmissionKind::RemoteAutomatic { .. } => {
                matches!(
                    run.admission.trigger,
                    RoutineExecutionTrigger::Schedule { .. }
                        | RoutineExecutionTrigger::Event { .. }
                ) && matches!(
                    run.admission.initiator,
                    RoutineRunInitiator::Automatic { .. }
                )
            }
        };
        if run.routine_run_id != self.scope.routine_run_id
            || run.routine_id != self.scope.routine_id
            || run.launch_id != Some(self.scope.launch_id.as_str())
            || !valid_trigger
        {
            return Err(wrong().into());
        }
        let mut admission = run.admission.clone();
        self.bind_initial_admission(&mut admission)?;
        let run = NewAdmittedRoutineRun {
            admission: &admission,
            ..run
        };
        validate_admission(&run)?;
        let RoutineExecutionAgent::Agent {
            agent: Some(agent), ..
        } = &admission.executor
        else {
            return Err(wrong().into());
        };

        let observe = || {
            recheck_prepared_source(
                host,
                owner,
                lease,
                runtime,
                &self.scope,
                &self.boot,
                &self.lease_generation,
                || observe_local_boot_session(host),
            )
        };
        let source = observe()?;
        if !selected() {
            return Err(wrong().into());
        }
        let accepted = host
            .observe_accepted_agent_work(lifecycle, owner, work, lease)
            .map_err(|_| wrong())?;
        if accepted.project() != &host.local_project_address(self.scope.project_id.clone())
            || !accepted.is_current_provisional_work(lifecycle, lease)
            || !matches!(accepted.work(), Work::AgentTurn { agent: actual, session: None, .. } if actual == agent)
            || host
                .validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
                .is_err()
        {
            return Err(wrong().into());
        }
        let original_source_is_current = || {
            host.validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
                .is_ok()
                && observe().is_ok_and(|current| {
                    current.index_key == source.index_key && current.space_path == source.space_path
                })
        };
        let selected_automatic = selection.as_ref().and_then(|selected| selected.automatic);
        let automatic_request =
            |repository_id: &str,
             coordination: AutomaticCoordination|
             -> Result<AutomaticAdmission, PreparedRoutineAdmissionError> {
                if let Some((expected, _)) = selected_automatic {
                    Ok(expected.bind_prepared_run(repository_id, coordination, run.clone())?)
                } else {
                    Ok(AutomaticAdmission::new(
                        repository_id,
                        coordination,
                        run.clone(),
                    )?)
                }
            };
        let plan = match kind {
            PreparedAdmissionKind::Manual => AdmissionPlan::Manual,
            PreparedAdmissionKind::LocalAutomatic {
                repository_id,
                coordination,
                expires_at,
                current_repository,
            } => {
                if expires_at < run.accepted_at {
                    return Err(wrong().into());
                }
                let repository = if let Some(selected) = current_repository {
                    let repository = PreparedRoutineRepository::observe_local(
                        selected.access,
                        selected.cli,
                        &source.space_path,
                        &host.config_dir().join(ACCESS_STORE_FILE),
                        &selected.snapshot,
                    )
                    .await?
                    .ok_or_else(wrong)?;
                    if repository.repository_id() != repository_id
                        || !repository
                            .repository_path()
                            .starts_with(&source.project_path)
                        || !source.space_path.starts_with(repository.repository_path())
                        || selected_automatic
                            .is_none_or(|(_, expected)| repository.repository_path() != expected)
                    {
                        return Err(wrong().into());
                    }
                    Some(Box::new(repository))
                } else {
                    None
                };
                AdmissionPlan::Local {
                    automatic: Box::new((
                        automatic_request(&repository_id, coordination)?,
                        expires_at,
                    )),
                    repository,
                }
            }
            PreparedAdmissionKind::RemoteAutomatic {
                access,
                cli,
                snapshot,
                coordination,
            } => {
                let repository = PreparedRoutineRepository::prepare_fresh_remote_claim(
                    access,
                    cli,
                    &source.project_path,
                    &source.space_path,
                    &host.config_dir().join(ACCESS_STORE_FILE),
                    &snapshot,
                    selected_automatic.map(|(intent, path)| (path, intent.repository_id())),
                    &original_source_is_current,
                )
                .await?
                .ok_or_else(wrong)?;
                if !repository
                    .repository_path()
                    .starts_with(&source.project_path)
                    || !source.space_path.starts_with(repository.repository_path())
                    || selected_automatic
                        .is_some_and(|(_, expected)| repository.repository_path() != expected)
                {
                    return Err(wrong().into());
                }
                let request = automatic_request(repository.repository_id(), coordination)?;
                AdmissionPlan::Remote {
                    request: Box::new(request),
                    repository: Box::new(repository),
                }
            }
        };
        // Verify the actual protected store before retaining a fence. This
        // opens nothing: a new/replaced cache must not supply admission.
        let database = runtime
            .routines()
            .observe_verified_incarnation(&source.index_key, &source.space_path)
            .await?;
        let current = observe()?;
        if current.index_key != source.index_key
            || current.space_path != source.space_path
            || selection
                .as_ref()
                .is_some_and(|selected| selected.database != database)
            || !selected()
            || host
                .validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
                .is_err()
        {
            return Err(wrong().into());
        }
        let intent = RoutineDiscoveryIntent::generate();
        let protection = lifecycle
            .protect_marked_routine_work(
                work,
                accepted.project(),
                accepted.work(),
                lease,
                &source.project_path,
                &self.scope,
                self.plan.id(),
                intent.id(),
            )
            .ok_or_else(wrong)?;

        // From here any interrupted/unknown result leaves the existing
        // protection in Lifecycle, including an incomplete marker write.
        let is_current = || {
            selected()
                && protection.matches(lease, &self.scope, self.plan.id())
                && host
                    .validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
                    .is_ok()
                && observe().is_ok_and(|current| {
                    current.index_key == source.index_key && current.space_path == source.space_path
                })
        };
        if !is_current() {
            return Err(wrong().into());
        }
        let marker = owner
            .prepare_routine_discovery_at_incarnation(
                host,
                lease,
                runtime,
                &intent,
                &run,
                database,
                &protection,
            )
            .await?;
        if marker.database_incarnation() != database || !is_current() {
            return Err(wrong().into());
        }

        // Only this exact prepared attempt can produce a live action
        // handoff. Remote uses the same Work, marker owner and protection;
        // the existing CAS executes outside SQLite under those retained holds.
        let (admitted, cleared, automatic) = match plan {
            AdmissionPlan::Manual => {
                let (result, cleared) = owner
                    .admit_marked_routine(
                        host,
                        lease,
                        runtime,
                        &marker,
                        &MarkedRoutineAdmission::Manual(run.clone()),
                        &protection,
                        None,
                        is_current,
                    )
                    .await?;
                let admitted = match result {
                    MarkedRoutineAdmitResult::Manual(result) => match *result {
                        RoutineRunAdmitResult::Admitted(record) => Ok(record),
                        refused => Err(PreparedRefusal::Ordinary(Box::new(
                            MarkedRoutineAdmitResult::Manual(Box::new(refused)),
                        ))),
                    },
                    refused @ MarkedRoutineAdmitResult::ClearancePending(_) => {
                        Err(PreparedRefusal::Ordinary(Box::new(refused)))
                    }
                    _ => return Err(wrong().into()),
                };
                (admitted, cleared, None)
            }
            AdmissionPlan::Local {
                automatic,
                repository,
            } => {
                let (result, cleared) = owner
                    .admit_marked_routine(
                        host,
                        lease,
                        runtime,
                        &marker,
                        &MarkedRoutineAdmission::LocalAutomatic {
                            request: &automatic.0,
                            expires_at: automatic.1,
                        },
                        &protection,
                        repository.as_deref(),
                        is_current,
                    )
                    .await?;
                let admitted = match result {
                    MarkedRoutineAdmitResult::LocalAutomatic(AutomaticAdmitResult::Admitted(
                        record,
                    )) => Ok(*record),
                    refused => Err(PreparedRefusal::Ordinary(Box::new(refused))),
                };
                (
                    admitted,
                    cleared,
                    Some(MarkedAutomaticStart::Local {
                        automatic,
                        repository,
                    }),
                )
            }
            AdmissionPlan::Remote {
                request,
                repository,
            } => {
                let (result, cleared) = owner
                    .admit_marked_remote_routine(
                        host,
                        lease,
                        runtime,
                        &marker,
                        &request,
                        &repository,
                        &protection,
                        is_current,
                    )
                    .await
                    .map_err(|error| match error {
                        RoutineDiscoveryError::Git(error) => {
                            PreparedRoutineAdmissionError::Git(error)
                        }
                        other => PreparedRoutineAdmissionError::Discovery(other),
                    })?;
                match result {
                    MarkedRemoteResolution::ClearancePending(record) => (
                        Err(PreparedRefusal::Remote(
                            PreparedRemoteRefusal::ClearancePending(record),
                        )),
                        cleared,
                        None,
                    ),
                    MarkedRemoteResolution::Refused(result) => (
                        Err(PreparedRefusal::Remote(PreparedRemoteRefusal::Prepare(
                            result,
                        ))),
                        cleared,
                        None,
                    ),
                    MarkedRemoteResolution::Unresolved(reason) if !cleared => (
                        Err(PreparedRefusal::Remote(PreparedRemoteRefusal::Unresolved(
                            reason,
                        ))),
                        false,
                        None,
                    ),
                    MarkedRemoteResolution::Lost if cleared => (
                        Err(PreparedRefusal::Remote(PreparedRemoteRefusal::ResolvedLoss)),
                        true,
                        None,
                    ),
                    MarkedRemoteResolution::Admitted(action) if !cleared => (
                        Ok(action.record().clone()),
                        false,
                        Some(MarkedAutomaticStart::Remote { action, repository }),
                    ),
                    _ => return Err(wrong().into()),
                }
            }
        };
        match admitted {
            Ok(record) => {
                if cleared
                    || !is_current()
                    || !record.matches_unbound_execution_scope(
                        &self.scope,
                        &self.boot,
                        self.plan.id(),
                    )
                {
                    return Err(wrong().into());
                }
                Ok(PreparedMarkedResult::Admitted(Box::new(
                    AdmittedPreparedRoutineExecution {
                        prepared: self,
                        start: MarkedStart {
                            marker,
                            accepted,
                            protection,
                            record,
                            store: runtime.routines().clone(),
                            automatic,
                        },
                    },
                )))
            }
            Err(refused) => {
                if cleared {
                    let proof = VerifiedNeverStartedRoutine {
                        protection: &protection,
                        scope: &self.scope,
                        scope_id: self.plan.id(),
                    };
                    if !is_current() || !protection.release_never_started(&proof) {
                        return Err(wrong().into());
                    }
                }
                Ok(PreparedMarkedResult::Refused {
                    result: refused,
                    never_started_cleared: cleared,
                })
            }
        }
    }
}

#[cfg(all(test, windows))]
#[path = "windows_protected_tests.rs"]
mod windows_protected_tests;
