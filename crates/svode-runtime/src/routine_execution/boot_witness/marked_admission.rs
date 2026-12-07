//! Prepared marked manual/automatic admission before any launch effect. The
//! original Work's protection covers both the marker and the row commit.

use super::*;
use crate::{
    identity::AcceptedHostWorkWitness,
    local::{RoutineDiscoveryError, RoutineDiscoveryIntent, RoutineDiscoveryMarker},
};
use svode_core::routines::{
    automatic_admission::{AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination},
    model::{RoutineExecutionTrigger, RoutineRunInitiator},
    operational::{NewAdmittedRoutineRun, RoutineRunAdmitResult, validate_admission},
    store_state::{MarkedRoutineAdmission, MarkedRoutineAdmitResult},
};

#[derive(Debug, thiserror::Error)]
pub enum PreparedRoutineAdmissionError {
    #[error(transparent)]
    Source(#[from] RoutineBootRecoveryError),
    #[error(transparent)]
    Discovery(#[from] RoutineDiscoveryError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
}

/// This is an internal prepared admission result, not a new product
/// outcome. A refusal still carries the existing core result.
pub enum PreparedManualAdmissionResult {
    Admitted(Box<AdmittedPreparedRoutineExecution>),
    Refused {
        result: Box<RoutineRunAdmitResult>,
        never_started_cleared: bool,
    },
}

/// Automatic outcomes keep the existing local claim/coordination result.
pub enum PreparedAutomaticAdmissionResult {
    Admitted(Box<AdmittedPreparedRoutineExecution>),
    Refused {
        result: AutomaticAdmitResult,
        never_started_cleared: bool,
    },
}

enum PreparedAdmissionKind<'a> {
    Manual,
    LocalAutomatic {
        repository_id: &'a str,
        coordination: AutomaticCoordination,
        expires_at: DateTime<Utc>,
    },
}

enum PreparedMarkedResult {
    Admitted(Box<AdmittedPreparedRoutineExecution>),
    Refused {
        result: Box<MarkedRoutineAdmitResult>,
        never_started_cleared: bool,
    },
}

/// Only the actual committed Admitted result constructs this one-shot
/// handoff to the existing scoped start. It cannot be replayed from a row.
pub struct AdmittedPreparedRoutineExecution {
    prepared: PreparedLocalRoutineExecution,
    start: MarkedStart,
}

pub(super) struct MarkedStart {
    pub(super) marker: RoutineDiscoveryMarker,
    pub(super) accepted: AcceptedHostWorkWitness,
    pub(super) protection: RoutineWorkProtection,
    pub(super) record: RoutineRunRecord,
    store: Arc<RoutineStoreState>,
    pub(super) automatic: Option<(AutomaticAdmission, DateTime<Utc>)>,
}

impl MarkedStart {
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
            .await
    }
}

impl AdmittedPreparedRoutineExecution {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.start.record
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
                let MarkedRoutineAdmitResult::Manual(result) = *result else {
                    return Err(RoutineBootRecoveryError::WrongScope.into());
                };
                Ok(PreparedManualAdmissionResult::Refused {
                    result,
                    never_started_cleared,
                })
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
    ) -> Result<PreparedAutomaticAdmissionResult, PreparedRoutineAdmissionError> {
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
                    repository_id,
                    coordination,
                    expires_at,
                },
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
                let MarkedRoutineAdmitResult::LocalAutomatic(result) = *result else {
                    return Err(RoutineBootRecoveryError::WrongScope.into());
                };
                Ok(PreparedAutomaticAdmissionResult::Refused {
                    result,
                    never_started_cleared,
                })
            }
        }
    }

    async fn admit_marked(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        work: &WorkLease,
        run: NewAdmittedRoutineRun<'_>,
        kind: PreparedAdmissionKind<'_>,
    ) -> Result<PreparedMarkedResult, PreparedRoutineAdmissionError> {
        let wrong = || RoutineBootRecoveryError::WrongScope;
        let valid_trigger = match &kind {
            PreparedAdmissionKind::Manual => {
                matches!(run.admission.trigger, RoutineExecutionTrigger::Manual)
                    && matches!(
                        run.admission.initiator,
                        RoutineRunInitiator::Explicit { .. }
                    )
            }
            PreparedAdmissionKind::LocalAutomatic { .. } => {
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

        let automatic = match kind {
            PreparedAdmissionKind::Manual => None,
            PreparedAdmissionKind::LocalAutomatic {
                repository_id,
                coordination,
                expires_at,
            } => {
                if expires_at < run.accepted_at {
                    return Err(wrong().into());
                }
                Some((
                    AutomaticAdmission::new(repository_id, coordination, run.clone())?,
                    expires_at,
                ))
            }
        };
        let request = if let Some((request, expires_at)) = &automatic {
            MarkedRoutineAdmission::LocalAutomatic {
                request,
                expires_at: *expires_at,
            }
        } else {
            MarkedRoutineAdmission::Manual(run.clone())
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
        // Verify the actual protected store before retaining a fence. This
        // opens nothing: a new/replaced cache must not supply admission.
        let database = runtime
            .routines()
            .observe_verified_incarnation(&source.index_key, &source.space_path)
            .await?;
        let current = observe()?;
        if current.index_key != source.index_key
            || current.space_path != source.space_path
            || host
                .validate_accepted_agent_work(lifecycle, owner, lease, &accepted)
                .is_err()
        {
            return Err(wrong().into());
        }
        let protection = lifecycle
            .protect_routine_work(
                work,
                accepted.project(),
                accepted.work(),
                lease,
                &source.project_path,
                &self.scope,
                self.plan.id(),
            )
            .ok_or_else(wrong)?;

        // From here any interrupted/unknown result leaves the existing
        // protection in Lifecycle, including an incomplete marker write.
        let is_current = || {
            protection.matches(lease, &self.scope, self.plan.id())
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
        let intent = RoutineDiscoveryIntent::generate();
        let marker = owner
            .prepare_routine_discovery_at_incarnation(
                host,
                lease,
                runtime,
                &intent,
                &run,
                Some(database),
            )
            .await?;
        if marker.database_incarnation() != database || !is_current() {
            return Err(wrong().into());
        }

        let (result, cleared) = owner
            .admit_marked_routine(host, lease, runtime, &marker, &request, is_current)
            .await?;
        let admitted = match result {
            MarkedRoutineAdmitResult::Manual(result) => match *result {
                RoutineRunAdmitResult::Admitted(record) => Ok(record),
                refused => Err(MarkedRoutineAdmitResult::Manual(Box::new(refused))),
            },
            MarkedRoutineAdmitResult::LocalAutomatic(AutomaticAdmitResult::Admitted(record)) => {
                Ok(*record)
            }
            refused => Err(refused),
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
                    result: Box::new(refused),
                    never_started_cleared: cleared,
                })
            }
        }
    }
}
