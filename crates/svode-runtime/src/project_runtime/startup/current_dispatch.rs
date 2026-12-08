//! Neutral preparation of a current Routine from the same elected server,
//! live startup gate, physical claim, repository lock and verified cache.
//! No successful result grants admission or can release an execution scope.

use super::*;
use crate::{
    RuntimeError,
    error::AppError,
    routine_execution::dispatch_preflight::{
        Readiness, ReadyExecutor, executor_readiness, property_dispatch_paths,
        resolve_current_executor,
    },
    routines::host::{RoutineMutationRuntime, authorize_mutation_snapshot, mutation_repository},
};
use svode_agents::host::AgentSetupHost;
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
        dispatch::{
            RoutineDispatchCandidate, RoutineDispatchRequest, RoutineDispatchSelection,
            select_dispatch_candidate,
        },
        model::{
            ResolvedRoutineOwner, RoutineAction, RoutineDispatchBlockedCode, RoutineExecutionOwner,
            RoutineLaunchRefusal, RoutineOwnerInputKind, RoutineRunRecord,
        },
        operational::{
            QueuedRoutineEvent, RoutineAdmissionBlocker,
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
        let denied = || CurrentRoutinePreflightError::SourceUnavailable;
        let gate = self.startup.as_ref().ok_or_else(denied)?;
        let original = gate.current_source(lifecycle, address, descriptor, None)?;
        // Same ordering as project opening/closing: retain the existing
        // project service boundary, then the actual repository lock.
        let _project = self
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
        let lock = git.get_lock(&repository).await;
        let _repository = lock.lock().await;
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
            if fresh.catalog_fingerprint != snapshot.catalog_fingerprint
                || fresh.routines != snapshot.routines
                || fresh.diagnostics != snapshot.diagnostics
            {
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
                return Ok(CurrentRoutineDispatch::Blocked {
                    code,
                    message,
                    current_fingerprint,
                    refusal: None,
                });
            }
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
                return Ok(CurrentRoutineDispatch::blocked(
                    RoutineDispatchBlockedCode::RepositoryAccessDenied,
                    error.to_string(),
                ));
            }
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
            return Ok(blocker);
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
                        return Ok(CurrentRoutineDispatch::Blocked {
                            code,
                            message,
                            refusal,
                            current_fingerprint: None,
                        });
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
                    return Ok(CurrentRoutineDispatch::blocked(
                        RoutineDispatchBlockedCode::UnsupportedAction,
                        "update_properties requires a live trigger entry and valid mutation paths",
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
                return Ok(CurrentRoutineDispatch::blocked(
                    RoutineDispatchBlockedCode::RepositoryAccessDenied,
                    error.to_string(),
                ));
            }
        };
        if current_access != access_snapshot {
            return Err(denied());
        }
        if let Some(blocker) = read_blocker().await? {
            return Ok(blocker);
        }
        Ok(CurrentRoutineDispatch::Ready(Box::new(
            CurrentRoutineReady {
                address: address.clone(),
                source,
                database: store.incarnation(),
                candidate,
                fingerprint,
                repository,
                access: current_access,
                action,
            },
        )))
    }
}
