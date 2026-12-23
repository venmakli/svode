//! Prepared local execution of one durably admitted Collection event action.
//! No scheduler, caller dispatch, process scope or recovery writer is added.

use std::path::PathBuf;

use chrono::Utc;
use sqlx::SqlitePool;
use svode_core::{
    collections::engine::{ItemFieldBatchIntent, resolve_collection_schema_result},
    git::access::{RepositoryAccessBlocker, RepositoryAccessRefusal},
    index::IndexKey,
    page::{
        PageError,
        dates::GitDateExecutor,
        ensure_path_in_space,
        fields::{PageFieldUpdate, update_for_routine},
        identity::resolve_markdown_identity_for_path,
        nonce::WriteNonceRegistry,
        resolve_page_target,
        write::PageRuntime,
    },
    routines::{
        RoutineStoreError,
        automatic_admission::{
            AdmittedPropertyAction, PermittedPropertyAction, fail_admitted_property_action,
            permit_admitted_property_action, read_admitted_property_action,
            settle_permitted_property_action, verify_permitted_property_action,
        },
        model::{
            CollectionEvent, RoutineAction, RoutineExecutionOwner, RoutineExecutionTrigger,
            RoutineOwnerInputKind, RoutineRunTerminalStatus,
        },
        operational::RoutineRunChangeResult,
        service::resolve_owner,
    },
    runtime::identity::RuntimeIdentity,
};

use crate::{
    error::AppError,
    identity::{ProjectAddress, RuntimeHost},
    local::{LocalOwner, ProjectLease},
    project_runtime::ProjectRuntime,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::{
    channel::RequestAddress,
    git::service::GitService,
    lifecycle::{Lifecycle, PropertyRoutineIntent, RoutineWorkProtection, Work, WorkLease},
    local::{
        MarkedPropertySettlement, MarkedRemoteResolution, RoutineDiscoveryError,
        RoutineDiscoveryIntent, RoutineDiscoveryMarker,
    },
    project_runtime::CurrentPropertySelection,
    routine_execution::boot_witness::{
        BootSessionReadError, PreparedRemoteRefusal, observe_local_boot_session,
    },
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::routines::{
    automatic_admission::{
        AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination,
        MarkedAdmittedPropertyAction, local_automatic_lease_expiry,
    },
    boot_witness::{LocalBootObservation, PropertyOwnerBootWitness, RoutinePhysicalBootBinding},
    model::{RoutineExecutionAgent, RoutineOwnerKind, RoutineRunInitiator, RoutineRunRecord},
    operational::{NewAdmittedRoutineRun, validate_admission},
    store_state::{MarkedRoutineAdmission, MarkedRoutineAdmitResult, RoutineStoreState},
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::git::{
    GitError,
    access::{
        ACCESS_STORE_FILE, PreparedRoutineRepository, RepositoryAccessSnapshot,
        RepositoryAccessState, RepositoryAccessStatus, RoutineClaimAttempt,
    },
    cli::GitCli,
};

/// Internal operation identity for the actual accepted property Work, not a
/// public command or an authority inferred from a connection/readback.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub const PROPERTY_ACTION_WORK_OPERATION: &str = "routine_update_properties";

#[derive(Debug, thiserror::Error)]
pub enum PropertyActionError {
    #[error("The admitted Routine property action or its current source is unavailable")]
    Unavailable,
    #[error("The Routine property action outcome could not be durably settled")]
    SettlementUnconfirmed,
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error(transparent)]
    Mutation(#[from] AppError),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[error(transparent)]
    Discovery(#[from] RoutineDiscoveryError),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[error(transparent)]
    Git(#[from] GitError),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[error(transparent)]
    Boot(#[from] BootSessionReadError),
}

impl From<PageError> for PropertyActionError {
    fn from(error: PageError) -> Self {
        Self::Mutation(error.into())
    }
}

impl RepositoryAccessRefusal for PropertyActionError {
    fn access_blockers(&self) -> Option<&[RepositoryAccessBlocker]> {
        match self {
            Self::Mutation(error) => error.access_blockers(),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq)]
struct PropertySpace {
    project: PathBuf,
    space: PathBuf,
    space_id: String,
    key: IndexKey,
    physical: [String; 4],
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl PropertySpace {
    fn physical_binding(&self) -> Option<RoutinePhysicalBootBinding> {
        let [installation, ownership, project, space] = self.physical.clone();
        RoutinePhysicalBootBinding::new(installation, ownership, project, space)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
type PropertyBootObserver<'a> =
    &'a (dyn Fn() -> Result<LocalBootObservation, BootSessionReadError> + Sync);

#[derive(PartialEq, Eq)]
struct LiveEntry {
    path: String,
    owner_key: String,
}

struct AcceptingSource<'a> {
    host: &'a RuntimeHost,
    owner: &'a LocalOwner,
    lease: &'a ProjectLease,
    runtime: &'a ProjectRuntime,
    address: &'a ProjectAddress,
    space_id: Option<&'a str>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    retained: Option<&'a RetainedProperty<'a>>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    unmarked_run_id: Option<&'a str>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    read_boot: PropertyBootObserver<'a>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct RetainedProperty<'a> {
    protection: RoutineWorkProtection,
    intent: PropertyRoutineIntent,
    marker: Option<RoutineDiscoveryMarker>,
    space: PropertySpace,
    collection_key: String,
    store: Arc<RoutineStoreState>,
    repository: Option<PropertyRepositoryBinding<'a>>,
    current: Option<Box<CurrentPropertyHold<'a>>>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
enum PropertyRepositoryBinding<'a> {
    Local(Box<PreparedRoutineRepository<'a>>),
    Remote {
        repository: Box<PreparedRoutineRepository<'a>>,
        candidate: RoutineClaimAttempt,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct CurrentPropertyHold<'a> {
    selection: CurrentPropertySelection<'a>,
    // Dropping the original WorkLease would retain but make the existing
    // property protection non-actionable. The original handoff owns it.
    _work: WorkLease,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl PropertyRepositoryBinding<'_> {
    fn repository(&self) -> &PreparedRoutineRepository<'_> {
        match self {
            Self::Local(repository) | Self::Remote { repository, .. } => repository,
        }
    }

    async fn verify_current(&self) -> Result<bool, GitError> {
        let candidate = match self {
            Self::Local(_) => None,
            Self::Remote { candidate, .. } => Some(candidate),
        };
        self.repository().verify_current(candidate).await
    }
}

/// Created only after descriptor-bound clearance by the exact accepting
/// owner, whether a definite non-admission or committed property terminal.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) struct VerifiedPropertyRoutineClearance<'a> {
    protection: &'a RoutineWorkProtection,
    intent: &'a PropertyRoutineIntent,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl VerifiedPropertyRoutineClearance<'_> {
    pub(crate) fn protection(&self) -> &RoutineWorkProtection {
        self.protection
    }
    pub(crate) fn intent(&self) -> &PropertyRoutineIntent {
        self.intent
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl RetainedProperty<'_> {
    fn repository(&self) -> Option<&PreparedRoutineRepository<'_>> {
        self.repository
            .as_ref()
            .map(PropertyRepositoryBinding::repository)
    }

    fn release(&self) -> Result<(), PropertyActionError> {
        if !self
            .protection
            .release_property(&VerifiedPropertyRoutineClearance {
                protection: &self.protection,
                intent: &self.intent,
            })
        {
            return Err(PropertyActionError::Unavailable);
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum PreparedPropertyAdmissionResult {
    ClearancePending {
        record: Box<RoutineRunRecord>,
        never_started_cleared: bool,
    },
    Admitted(Box<AdmittedPreparedPropertyExecution<'static>>),
    Refused {
        result: AutomaticAdmitResult,
        never_started_cleared: bool,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum PreparedRemotePropertyAdmissionResult<'a> {
    Admitted(Box<AdmittedPreparedPropertyExecution<'a>>),
    Refused {
        result: PreparedRemoteRefusal,
        never_started_cleared: bool,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
enum PreparedPropertyKind<'a> {
    Local {
        repository_id: String,
        expires_at: chrono::DateTime<Utc>,
        current_repository: Option<SelectedLocalPropertyRepository<'a>>,
    },
    Remote {
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: Box<RepositoryAccessSnapshot>,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct SelectedLocalPropertyRepository<'a> {
    access: &'a RepositoryAccessState,
    cli: &'a GitCli,
    snapshot: Box<RepositoryAccessSnapshot>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) enum PreparedPropertyRefusal {
    ClearancePending(Box<RoutineRunRecord>),
    Local(AutomaticAdmitResult),
    Remote(PreparedRemoteRefusal),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) enum PreparedPropertyResult<'a> {
    Admitted(Box<AdmittedPreparedPropertyExecution<'a>>),
    Refused {
        result: PreparedPropertyRefusal,
        never_started_cleared: bool,
    },
}

/// The one-shot actual admitted marked property action, with its original
/// operation Work and physical discovery identity. Dropping it retains the
/// fence; an ordinary saved-row read cannot recreate this handoff.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct AdmittedPreparedPropertyExecution<'a> {
    action: PropertyAdmission,
    retained: RetainedProperty<'a>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl AdmittedPreparedPropertyExecution<'_> {
    pub fn record(&self) -> &svode_core::routines::model::RoutineRunRecord {
        self.action.action().record()
    }

    pub fn definition(&self) -> &svode_core::routines::model::RoutineDefinition {
        self.action.action().definition()
    }

    pub fn event(&self) -> &svode_core::routines::observation::CollectionEventPayload {
        self.action.action().event()
    }

    pub fn work_id(&self) -> u64 {
        self.retained.protection.original_work_id()
    }

    /// Isolated acceptance only: positively observe the original current
    /// property handoff's still-actionable Work, physical source, repository
    /// and selected consent/definition without consuming its action gate.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn verify_current_handoff_for_test(
        &self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        runtime: &ProjectRuntime,
    ) -> Result<(), PropertyActionError> {
        let current = self
            .retained
            .current
            .as_ref()
            .ok_or(PropertyActionError::Unavailable)?;
        let source = AcceptingSource {
            host,
            owner,
            runtime,
            lease: current.selection.claim(),
            address: current.selection.project(),
            space_id: current.selection.space_id(),
            retained: Some(&self.retained),
            unmarked_run_id: None,
            read_boot: &|| observe_local_boot_session(host),
        };
        source
            .verify_current_property_action(self.action.action())
            .await?;
        Ok(())
    }

    // The current elected handoff has exactly one actual accepting path;
    // it uses its retained source and the existing service's Git effects.
    pub(crate) async fn execute_current(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        runtime: &ProjectRuntime,
        git: &GitService,
        nonces: &WriteNonceRegistry,
    ) -> Result<
        (
            RoutineRunTerminalStatus,
            svode_core::routines::model::RoutineInvalidationPayload,
        ),
        PropertyActionError,
    > {
        use svode_core::git::{
            host::GitHost,
            version_context::{VersionWork, scope_project},
        };
        use svode_core::routines::model::RoutineInvalidationPayload;

        let current = self
            .retained
            .current
            .as_ref()
            .ok_or(PropertyActionError::Unavailable)?;
        let selection = &current.selection;
        let project = selection.owner().project_path.clone();
        let invalidation = RoutineInvalidationPayload::from_owner(selection.owner());
        let source = AcceptingSource {
            host,
            owner,
            runtime,
            lease: selection.claim(),
            address: selection.project(),
            space_id: selection.space_id(),
            retained: Some(&self.retained),
            unmarked_run_id: None,
            read_boot: &|| observe_local_boot_session(host),
        };
        let cli = git.runtime().cli()?;
        // This is automatic local-owner work, not the most recently
        // connected client (nor an ambient remotely authenticated request).
        // The shared Git owner captures the existing local author at begin.
        let execute = async {
            let space = source
                .verify_current_property_action(self.action.action())
                .await?;
            Box::pin(execute_property_action_on(
                source,
                space,
                self.action,
                nonces,
                Some(cli),
                |paths| async move {
                    git.authorize_paths(paths.clone()).await.map_err(|error| {
                        crate::git::access::mutation_error(error, selection.repository())
                    })?;
                    Ok(paths)
                },
                Some(git),
            ))
            .await
        };
        let status = VersionWork::unscoped(scope_project(project, Box::pin(execute))).await?;
        Ok((status, invalidation))
    }

    pub async fn execute<E, F, Fut>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        project: &ProjectAddress,
        space_id: Option<&str>,
        nonces: &WriteNonceRegistry,
        git_dates: Option<&E>,
        authorize: F,
    ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
    where
        E: GitDateExecutor,
        F: Fn(Vec<PathBuf>) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
    {
        self.execute_with_boot(
            host,
            owner,
            lease,
            runtime,
            project,
            space_id,
            nonces,
            git_dates,
            authorize,
            &|| observe_local_boot_session(host),
        )
        .await
    }

    async fn execute_with_boot<E, F, Fut>(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        runtime: &ProjectRuntime,
        project: &ProjectAddress,
        space_id: Option<&str>,
        nonces: &WriteNonceRegistry,
        git_dates: Option<&E>,
        authorize: F,
        read_boot: PropertyBootObserver<'_>,
    ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
    where
        E: GitDateExecutor,
        F: Fn(Vec<PathBuf>) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
    {
        // The original current selector must use the actual placement Git
        // boundary above; the older isolated marked path cannot bypass it.
        if self.retained.current.is_some() {
            return Err(PropertyActionError::Unavailable);
        }
        let source = AcceptingSource {
            host,
            owner,
            lease,
            runtime,
            address: project,
            space_id,
            retained: Some(&self.retained),
            unmarked_run_id: None,
            read_boot,
        };
        let space = source
            .verify_current_property_action(self.action.action())
            .await?;
        // The same marked executor retains the original owner and action,
        // but its nested retained-store/Page futures are large. Do not
        // inline that entire async state into every accepting caller.
        Box::pin(execute_property_action_on(
            source,
            space,
            self.action,
            nonces,
            git_dates,
            authorize,
            None,
        ))
        .await
    }
}

/// Prepare exactly the already accepted local automatic Collection action.
/// The ordinary addressed Operation must already exist in Lifecycle; no
/// additional Work/claim or process scope is invented here.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub async fn admit_prepared_local_property_action(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    runtime: &ProjectRuntime,
    lifecycle: &Lifecycle,
    work: &WorkLease,
    project: &ProjectAddress,
    space_id: Option<&str>,
    run: NewAdmittedRoutineRun<'_>,
    repository_id: &str,
    coordination: AutomaticCoordination,
    expires_at: chrono::DateTime<Utc>,
) -> Result<PreparedPropertyAdmissionResult, PropertyActionError> {
    match Box::pin(admit_prepared_property_action(
        host,
        owner,
        lease,
        runtime,
        lifecycle,
        work,
        project,
        space_id,
        run,
        coordination,
        PreparedPropertyKind::Local {
            repository_id: repository_id.to_owned(),
            expires_at,
            current_repository: None,
        },
        None,
        &|| observe_local_boot_session(host),
    ))
    .await?
    {
        PreparedPropertyResult::Admitted(execution) => {
            Ok(PreparedPropertyAdmissionResult::Admitted(execution))
        }
        PreparedPropertyResult::Refused {
            result: PreparedPropertyRefusal::Local(result),
            never_started_cleared,
        } => Ok(PreparedPropertyAdmissionResult::Refused {
            result,
            never_started_cleared,
        }),
        PreparedPropertyResult::Refused {
            result: PreparedPropertyRefusal::ClearancePending(record),
            never_started_cleared,
        } => Ok(PreparedPropertyAdmissionResult::ClearancePending {
            record,
            never_started_cleared,
        }),
        _ => Err(PropertyActionError::Unavailable),
    }
}

/// The original accepted property Operation now uses the actual shared
/// remote prepare/permit/submit/resolve path. No process or ACP scope.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub async fn admit_prepared_remote_property_action<'a>(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    runtime: &ProjectRuntime,
    lifecycle: &Lifecycle,
    work: &WorkLease,
    project: &ProjectAddress,
    space_id: Option<&str>,
    run: NewAdmittedRoutineRun<'_>,
    access: &'a RepositoryAccessState,
    cli: &'a GitCli,
    snapshot: &RepositoryAccessSnapshot,
    coordination: AutomaticCoordination,
) -> Result<PreparedRemotePropertyAdmissionResult<'a>, PropertyActionError> {
    match Box::pin(admit_prepared_property_action(
        host,
        owner,
        lease,
        runtime,
        lifecycle,
        work,
        project,
        space_id,
        run,
        coordination,
        PreparedPropertyKind::Remote {
            access,
            cli,
            snapshot: Box::new(snapshot.clone()),
        },
        None,
        &|| observe_local_boot_session(host),
    ))
    .await?
    {
        PreparedPropertyResult::Admitted(execution) => {
            Ok(PreparedRemotePropertyAdmissionResult::Admitted(execution))
        }
        PreparedPropertyResult::Refused {
            result: PreparedPropertyRefusal::Remote(result),
            never_started_cleared,
        } => Ok(PreparedRemotePropertyAdmissionResult::Refused {
            result,
            never_started_cleared,
        }),
        _ => Err(PropertyActionError::Unavailable),
    }
}

/// The elected current dispatcher brings its original locked selection
/// and accepted addressed Work. Both local and remote use the same
/// existing marked property admission, not a separate action owner.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) async fn admit_current_property_action<'a>(
    host: &RuntimeHost,
    owner: &LocalOwner,
    runtime: &ProjectRuntime,
    lifecycle: &Lifecycle,
    work: WorkLease,
    selection: CurrentPropertySelection<'a>,
    cli: &'a GitCli,
) -> Result<PreparedPropertyResult<'a>, PropertyActionError> {
    let run = selection.intent().run()?;
    let kind = match selection.access_snapshot().status {
        RepositoryAccessStatus::Local => PreparedPropertyKind::Local {
            repository_id: selection.intent().repository_id().into(),
            expires_at: local_automatic_lease_expiry(run.accepted_at),
            current_repository: Some(SelectedLocalPropertyRepository {
                access: selection.access_owner(),
                cli,
                snapshot: Box::new(selection.access_snapshot().clone()),
            }),
        },
        RepositoryAccessStatus::Writable => PreparedPropertyKind::Remote {
            access: selection.access_owner(),
            cli,
            snapshot: Box::new(selection.access_snapshot().clone()),
        },
        _ => return Err(PropertyActionError::Unavailable),
    };
    let result = Box::pin(admit_prepared_property_action(
        host,
        owner,
        selection.claim(),
        runtime,
        lifecycle,
        &work,
        selection.project(),
        selection.space_id(),
        run,
        selection.intent().coordination().clone(),
        kind,
        Some(&selection),
        &|| observe_local_boot_session(host),
    ))
    .await?;
    Ok(match result {
        PreparedPropertyResult::Admitted(mut admitted) => {
            admitted.retained.current = Some(Box::new(CurrentPropertyHold {
                selection,
                _work: work,
            }));
            PreparedPropertyResult::Admitted(admitted)
        }
        refusal => refusal,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn admit_prepared_property_action<'a>(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    runtime: &ProjectRuntime,
    lifecycle: &Lifecycle,
    work: &WorkLease,
    project: &ProjectAddress,
    space_id: Option<&str>,
    run: NewAdmittedRoutineRun<'_>,
    coordination: AutomaticCoordination,
    kind: PreparedPropertyKind<'a>,
    current: Option<&CurrentPropertySelection<'a>>,
    read_boot: PropertyBootObserver<'_>,
) -> Result<PreparedPropertyResult<'a>, PropertyActionError> {
    validate_admission(&run)?;
    let source = AcceptingSource {
        host,
        owner,
        lease,
        runtime,
        address: project,
        space_id,
        retained: None,
        unmarked_run_id: None,
        read_boot,
    };
    let space = source.observe_space()?;
    let admission = run.admission;
    if admission.project_id != project.project_id
        || admission.owner.space_id != space.space_id
        || admission.runtime != source.execution_owner()
        || admission.executor != RoutineExecutionAgent::Runtime
        || admission.owner.kind != RoutineOwnerKind::Collection
        || admission.boot_witness.is_some()
        || admission.execution_scope_id.is_some()
        || admission.property_owner_boot_witness.is_some()
        || !matches!(&admission.initiator, RoutineRunInitiator::Automatic { participant_id } if *participant_id == host.identity().owner().participant_id)
        || !matches!(
            run.definition.action,
            RoutineAction::UpdateProperties { .. }
        )
    {
        return Err(PropertyActionError::Unavailable);
    }
    let collection = resolve_owner(
        &space.project,
        &space.space,
        &space.space_id,
        &admission.owner.owner_path,
        RoutineOwnerInputKind::CollectionDirectory,
    )
    .map_err(|_| PropertyActionError::Unavailable)?;
    if collection.descriptor != admission.owner || collection.index_key != space.key {
        return Err(PropertyActionError::Unavailable);
    }
    let collection_key = LocalOwner::physical_directory_key(&collection.owner_root)
        .map_err(|_| PropertyActionError::Unavailable)?;
    let expected_work = Work::Operation {
        operation: PROPERTY_ACTION_WORK_OPERATION.into(),
        address: RequestAddress::Space {
            project: project.clone(),
            space_id: space_id.map(str::to_owned),
        },
    };
    let original_source_is_current = || {
        lifecycle.matches_provisional_property_work(work, project, &expected_work)
            && source.observe_space().is_ok_and(|current| current == space)
            && resolve_owner(
                &space.project,
                &space.space,
                &space.space_id,
                &admission.owner.owner_path,
                RoutineOwnerInputKind::CollectionDirectory,
            )
            .is_ok_and(|current| {
                current.descriptor == admission.owner
                    && current.index_key == space.key
                    && LocalOwner::physical_directory_key(&current.owner_root)
                        .is_ok_and(|key| key == collection_key)
            })
    };
    let selected_is_current =
        || current.is_none_or(CurrentPropertySelection::matches_current_before_action);
    if !selected_is_current() {
        return Err(PropertyActionError::Unavailable);
    }
    let (repository_id, expires_at, repository) = match kind {
        PreparedPropertyKind::Local {
            repository_id,
            expires_at,
            current_repository,
        } => {
            if expires_at < run.accepted_at {
                return Err(PropertyActionError::Unavailable);
            }
            let repository = if let Some(expected) = current_repository {
                let selected = current.ok_or(PropertyActionError::Unavailable)?;
                let repository = PreparedRoutineRepository::observe_local(
                    expected.access,
                    expected.cli,
                    &space.space,
                    &host.config_dir().join(ACCESS_STORE_FILE),
                    &expected.snapshot,
                )
                .await?
                .ok_or(PropertyActionError::Unavailable)?;
                if repository.repository_path() != selected.repository()
                    || repository.repository_id() != repository_id
                    || !repository.repository_path().starts_with(&space.project)
                    || !space.space.starts_with(repository.repository_path())
                {
                    return Err(PropertyActionError::Unavailable);
                }
                Some(Box::new(repository))
            } else {
                None
            };
            (repository_id, Some(expires_at), repository)
        }
        PreparedPropertyKind::Remote {
            access,
            cli,
            snapshot,
        } => {
            let repository = PreparedRoutineRepository::prepare_fresh_remote_claim(
                access,
                cli,
                &space.project,
                &space.space,
                &host.config_dir().join(ACCESS_STORE_FILE),
                &snapshot,
                current.map(|selected| (selected.repository(), selected.intent().repository_id())),
                &original_source_is_current,
            )
            .await?
            .ok_or(PropertyActionError::Unavailable)?;
            if !repository.repository_path().starts_with(&space.project)
                || !space.space.starts_with(repository.repository_path())
            {
                return Err(PropertyActionError::Unavailable);
            }
            (
                repository.repository_id().to_owned(),
                None,
                Some(Box::new(repository)),
            )
        }
    };
    if let Some(selected) = current {
        use svode_core::routines::automatic_admission::CurrentAutomaticResult;
        let unavailable = || PropertyActionError::Unavailable;
        let repository = repository.ok_or_else(unavailable)?;
        if repository.repository_id() != selected.intent().repository_id()
            || repository.repository_path() != selected.repository()
            || !original_source_is_current()
            || !selected_is_current()
        {
            return Err(unavailable());
        }
        let intent = PropertyRoutineIntent {
            intent_id: uuid::Uuid::new_v4(),
            routine_id: run.routine_id.into(),
            run_id: run.routine_run_id.into(),
            admission: admission.clone(),
        };
        let protection = lifecycle
            .protect_property_routine_work(
                work,
                project,
                &expected_work,
                lease,
                &space.project,
                &intent,
            )
            .filter(RoutineWorkProtection::release_with_work)
            .ok_or_else(unavailable)?;
        let store = runtime
            .routines()
            .hold_verified_discovery_store(&space.key, &space.space)
            .await?;
        if store.incarnation() != selected.database() {
            return Err(unavailable());
        }
        let result = Box::pin(store.admit_current_automatic(
            selected.intent(),
            &repository,
            expires_at.is_none(),
            || {
                protection.matches_property(lease, &intent)
                    && selected_is_current()
                    && source.observe_space().is_ok_and(|s| s == space)
                    && LocalOwner::physical_directory_key(&collection.owner_root)
                        .is_ok_and(|key| key == collection_key)
            },
        ))
        .await?;
        drop(store);
        let refused = |result| PreparedPropertyResult::Refused {
            result,
            never_started_cleared: true,
        };
        let remote = |reason| refused(PreparedPropertyRefusal::Remote(reason));
        let action = match result {
            CurrentAutomaticResult::Admitted(action) => action,
            CurrentAutomaticResult::Local(result) => {
                return Ok(refused(PreparedPropertyRefusal::Local(result)));
            }
            CurrentAutomaticResult::Remote(reason) => {
                return Ok(remote(PreparedRemoteRefusal::Prepare(reason)));
            }
            CurrentAutomaticResult::Lost => return Ok(remote(PreparedRemoteRefusal::ResolvedLoss)),
            CurrentAutomaticResult::Unresolved(reason) => {
                return Ok(remote(PreparedRemoteRefusal::Unresolved(reason)));
            }
        };
        let repository = match action.candidate() {
            Some(candidate) => PropertyRepositoryBinding::Remote {
                repository,
                candidate: candidate.clone(),
            },
            None => PropertyRepositoryBinding::Local(repository),
        };
        let action = action
            .into_property()
            .filter(|action| source.belongs(&space, action))
            .ok_or_else(unavailable)?;
        return Ok(PreparedPropertyResult::Admitted(Box::new(
            AdmittedPreparedPropertyExecution {
                action: PropertyAdmission::Ordinary(Box::new(action)),
                retained: RetainedProperty {
                    protection,
                    intent,
                    marker: None,
                    space,
                    collection_key,
                    store: runtime.routines().clone(),
                    repository: Some(repository),
                    current: None,
                },
            },
        )));
    }
    let discovery = RoutineDiscoveryIntent::generate();
    let physical = space
        .physical_binding()
        .ok_or(PropertyActionError::Unavailable)?;
    let mut admission = admission.clone();
    let witness = PropertyOwnerBootWitness::new(
        &admission,
        run.routine_id,
        run.routine_run_id,
        discovery.id(),
        host.identity().owner(),
        physical.clone(),
        read_boot()?,
    )
    .ok_or(PropertyActionError::Unavailable)?;
    admission.property_owner_boot_witness = Some(Box::new(witness));
    let run = NewAdmittedRoutineRun {
        admission: &admission,
        ..run
    };
    validate_admission(&run)?;
    let admission = run.admission;
    let request = if let Some(selected) = current {
        selected
            .intent()
            .bind_prepared_run(&repository_id, coordination, run.clone())?
    } else {
        AutomaticAdmission::new(&repository_id, coordination, run.clone())?
    };
    let exact_source = || {
        source.observe_space().is_ok_and(|current| current == space)
            && source.matches_property_boot(admission, &space)
            && resolve_owner(
                &space.project,
                &space.space,
                &space.space_id,
                &admission.owner.owner_path,
                RoutineOwnerInputKind::CollectionDirectory,
            )
            .is_ok_and(|current| {
                current.descriptor == admission.owner
                    && current.index_key == space.key
                    && LocalOwner::physical_directory_key(&current.owner_root)
                        .is_ok_and(|key| key == collection_key)
            })
    };
    let database = runtime
        .routines()
        .observe_verified_incarnation(&space.key, &space.space)
        .await?;
    if !exact_source()
        || !selected_is_current()
        || current.is_some_and(|selected| selected.database() != database)
    {
        return Err(PropertyActionError::Unavailable);
    }
    let intent = PropertyRoutineIntent {
        intent_id: discovery.id(),
        routine_id: run.routine_id.into(),
        run_id: run.routine_run_id.into(),
        admission: admission.clone(),
    };
    let protection = lifecycle
        .protect_property_routine_work(
            work,
            project,
            &expected_work,
            lease,
            &space.project,
            &intent,
        )
        .ok_or(PropertyActionError::Unavailable)?;
    let is_current =
        || protection.matches_property(lease, &intent) && exact_source() && selected_is_current();
    if !is_current() {
        return Err(PropertyActionError::Unavailable);
    }
    let marker = owner
        .prepare_routine_discovery_at_incarnation(
            host,
            lease,
            runtime,
            &discovery,
            &run,
            database,
            &protection,
        )
        .await?;
    if marker.database_incarnation() != database || !is_current() {
        return Err(PropertyActionError::Unavailable);
    }
    let (admitted, cleared) = if expires_at.is_none() {
        let repository = repository
            .as_deref()
            .ok_or(PropertyActionError::Unavailable)?;
        // Keep the large remote claim/resolve continuation out of the
        // parent property future on the native Windows thread stack.
        let (result, cleared) = Box::pin(owner.admit_marked_remote_routine(
            host,
            lease,
            runtime,
            &marker,
            &request,
            repository,
            &protection,
            is_current,
        ))
        .await?;
        let admitted = match result {
            MarkedRemoteResolution::PropertyAdmitted(action) if !cleared => Ok(action),
            MarkedRemoteResolution::ClearancePending(record) => Err(
                PreparedPropertyRefusal::Remote(PreparedRemoteRefusal::ClearancePending(record)),
            ),
            MarkedRemoteResolution::Refused(result) => Err(PreparedPropertyRefusal::Remote(
                PreparedRemoteRefusal::Prepare(result),
            )),
            MarkedRemoteResolution::Lost if cleared => Err(PreparedPropertyRefusal::Remote(
                PreparedRemoteRefusal::ResolvedLoss,
            )),
            MarkedRemoteResolution::Unresolved(reason) if !cleared => Err(
                PreparedPropertyRefusal::Remote(PreparedRemoteRefusal::Unresolved(reason)),
            ),
            _ => return Err(PropertyActionError::Unavailable),
        };
        (admitted, cleared)
    } else {
        let (result, cleared) = owner
            .admit_marked_routine(
                host,
                lease,
                runtime,
                &marker,
                &MarkedRoutineAdmission::LocalAutomatic {
                    request: &request,
                    expires_at: expires_at.ok_or(PropertyActionError::Unavailable)?,
                },
                &protection,
                repository.as_deref(),
                is_current,
            )
            .await?;
        let admitted = match result {
            MarkedRoutineAdmitResult::LocalPropertyAdmitted(action) if !cleared => Ok(action),
            MarkedRoutineAdmitResult::ClearancePending(record) => {
                Err(PreparedPropertyRefusal::ClearancePending(record))
            }
            MarkedRoutineAdmitResult::LocalAutomatic(result)
                if !matches!(result, AutomaticAdmitResult::Admitted(_)) =>
            {
                Err(PreparedPropertyRefusal::Local(result))
            }
            _ => return Err(PropertyActionError::Unavailable),
        };
        (admitted, cleared)
    };
    if !is_current() {
        return Err(PropertyActionError::Unavailable);
    }
    let mut retained = RetainedProperty {
        protection,
        intent,
        marker: Some(marker),
        space,
        collection_key,
        store: runtime.routines().clone(),
        repository: None,
        current: None,
    };
    match admitted {
        Ok(action) if !cleared && source.belongs(&retained.space, action.action()) => {
            if let Some(repository) = repository {
                let binding = if expires_at.is_some() {
                    if action.remote_candidate().is_some() {
                        return Err(PropertyActionError::Unavailable);
                    }
                    PropertyRepositoryBinding::Local(repository)
                } else {
                    let candidate = action
                        .remote_candidate()
                        .ok_or(PropertyActionError::Unavailable)?
                        .clone();
                    PropertyRepositoryBinding::Remote {
                        repository,
                        candidate,
                    }
                };
                if !binding.verify_current().await?
                    || !retained
                        .protection
                        .matches_property(lease, &retained.intent)
                    || !selected_is_current()
                    || !source
                        .observe_space()
                        .is_ok_and(|current| current == retained.space)
                {
                    return Err(PropertyActionError::Unavailable);
                }
                retained.repository = Some(binding);
            } else if action.remote_candidate().is_some() || current.is_some() {
                return Err(PropertyActionError::Unavailable);
            }
            Ok(PreparedPropertyResult::Admitted(Box::new(
                AdmittedPreparedPropertyExecution {
                    action: PropertyAdmission::Marked(action),
                    retained,
                },
            )))
        }
        Err(result) => {
            if cleared {
                retained.release()?;
            }
            Ok(PreparedPropertyResult::Refused {
                result,
                never_started_cleared: cleared,
            })
        }
        _ => Err(PropertyActionError::Unavailable),
    }
}

// Only one executor below handles the already accepted immutable action.
// The old isolated unmarked path remains available until cutover.
enum PropertyAdmission {
    Ordinary(Box<AdmittedPropertyAction>),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Marked(Box<MarkedAdmittedPropertyAction>),
}

impl PropertyAdmission {
    fn action(&self) -> &AdmittedPropertyAction {
        match self {
            Self::Ordinary(action) => action,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Self::Marked(action) => action.action(),
        }
    }
}

impl AcceptingSource<'_> {
    fn execution_owner(&self) -> RoutineExecutionOwner {
        RoutineExecutionOwner {
            machine_id: self.host.identity().machine.id,
            instance_id: self.host.identity().instance_id,
        }
    }

    fn observe_space(&self) -> Result<PropertySpace, PropertyActionError> {
        let unavailable = |_| PropertyActionError::Unavailable;
        let (machine, account) =
            RuntimeIdentity::read_local(self.host.config_dir()).map_err(unavailable)?;
        if machine.id != self.host.identity().machine.id || account != self.host.identity().owner()
        {
            return Err(PropertyActionError::Unavailable);
        }
        let target = self
            .host
            .resolve_space(self.address, self.space_id)
            .map_err(|_| PropertyActionError::Unavailable)?;
        let space_id = target.space_id.as_deref().unwrap_or("root");
        let source = resolve_owner(
            &target.project_path,
            &target.space_path,
            space_id,
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .map_err(|_| PropertyActionError::Unavailable)?;
        if !self.runtime.routines().is_protected()
            || !self
                .runtime
                .owns_project_lease(&source.project_path, self.lease)
        {
            return Err(PropertyActionError::Unavailable);
        }
        let physical = self
            .owner
            .physical_project_keys(
                self.host,
                self.lease,
                &source.project_path,
                &source.space_path,
            )
            .map_err(|_| PropertyActionError::Unavailable)?;
        Ok(PropertySpace {
            project: source.project_path,
            space: source.space_path,
            space_id: space_id.to_owned(),
            key: source.index_key,
            physical,
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn matches_property_boot(
        &self,
        admission: &svode_core::routines::model::RoutineRunAdmission,
        space: &PropertySpace,
    ) -> bool {
        let Some(witness) = admission.property_owner_boot_witness.as_deref() else {
            return false;
        };
        space.physical_binding().is_some_and(|physical| {
            (self.read_boot)().is_ok_and(|observation| {
                witness.matches_current(
                    self.execution_owner(),
                    self.host.identity().owner(),
                    &physical,
                    observation,
                )
            })
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn current_retained(&self) -> bool {
        self.retained.is_some_and(|retained| {
            retained
                .protection
                .matches_property(self.lease, &retained.intent)
                && retained.intent.admission.project_id == self.address.project_id
                && retained.intent.admission.runtime == self.execution_owner()
                && Arc::ptr_eq(&retained.store, self.runtime.routines())
                && match &retained.marker {
                    Some(marker) => {
                        retained
                            .intent
                            .admission
                            .property_owner_boot_witness
                            .as_deref()
                            == marker.property_owner_boot_witness()
                            && self
                                .matches_property_boot(&retained.intent.admission, &retained.space)
                    }
                    None => {
                        retained
                            .intent
                            .admission
                            .property_owner_boot_witness
                            .is_none()
                            && retained.current.is_some()
                    }
                }
                && self
                    .observe_space()
                    .is_ok_and(|current| current == retained.space)
                && resolve_owner(
                    &retained.space.project,
                    &retained.space.space,
                    &retained.space.space_id,
                    &retained.intent.admission.owner.owner_path,
                    RoutineOwnerInputKind::CollectionDirectory,
                )
                .is_ok_and(|current| {
                    current.descriptor == retained.intent.admission.owner
                        && current.index_key == retained.space.key
                        && LocalOwner::physical_directory_key(&current.owner_root)
                            .is_ok_and(|key| key == retained.collection_key)
                })
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn verify_current_property_action(
        &self,
        action: &AdmittedPropertyAction,
    ) -> Result<PropertySpace, PropertyActionError> {
        let space = self.observe_space()?;
        self.verify_retained().await?;
        if !self.current_selection_before_action() || !self.belongs(&space, action) {
            return Err(PropertyActionError::Unavailable);
        }
        Ok(space)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn current_selection_before_action(&self) -> bool {
        self.retained
            .and_then(|retained| retained.current.as_ref())
            .is_none_or(|current| current.selection.matches_current_before_action())
    }

    async fn verify_retained(&self) -> Result<(), PropertyActionError> {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(retained) = self.retained {
            if !self.current_retained() {
                return Err(PropertyActionError::Unavailable);
            }
            if let Some(repository) = &retained.repository {
                if !repository.verify_current().await? || !self.current_retained() {
                    return Err(PropertyActionError::Unavailable);
                }
            }
            if let Some(marker) = &retained.marker {
                self.owner
                    .verify_routine_discovery(self.host, self.lease, self.runtime, marker)
                    .await?;
            } else if let Some(current) = &retained.current
                && self
                    .runtime
                    .routines()
                    .observe_verified_incarnation(&retained.space.key, &retained.space.space)
                    .await?
                    != current.selection.database()
            {
                return Err(PropertyActionError::Unavailable);
            }
            if !self.current_retained() {
                return Err(PropertyActionError::Unavailable);
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(run_id) = self.unmarked_run_id {
            self.owner
                .verify_unmarked_property_run(self.host, &self.address.project_id, run_id)?;
        }
        Ok(())
    }

    async fn checked_pool(
        &self,
        expected: &PropertySpace,
    ) -> Result<SqlitePool, PropertyActionError> {
        self.verify_retained().await?;
        if self.observe_space()? != *expected {
            return Err(PropertyActionError::Unavailable);
        }
        let pool = self
            .runtime
            .routines()
            .reopen_current_verified(&expected.key, &expected.space)
            .await?;
        if self.observe_space()? != *expected {
            return Err(PropertyActionError::Unavailable);
        }
        self.verify_retained().await?;
        Ok(pool)
    }

    fn belongs(&self, space: &PropertySpace, action: &AdmittedPropertyAction) -> bool {
        action.record().admission.as_ref().is_some_and(|admission| {
            admission.project_id == self.address.project_id
                && admission.owner.space_id == space.space_id
                && admission.runtime == self.execution_owner()
                && admission.initiator.participant_id()
                    == self.host.identity().owner().participant_id
                && std::path::Path::new(&action.event().repository_path).is_absolute()
                && std::path::Path::new(&action.event().repository_path)
                    .canonicalize()
                    .is_ok_and(|repository| repository == space.space)
        })
    }

    async fn live_entry(
        &self,
        space: &PropertySpace,
        action: &AdmittedPropertyAction,
    ) -> Result<LiveEntry, AppError> {
        let refused = || {
            AppError::General(
                "The admitted Routine requires its live Collection trigger entry".into(),
            )
        };
        let admission = action.record().admission.as_ref().ok_or_else(refused)?;
        let RoutineExecutionTrigger::Event { event, entry_path } = &admission.trigger else {
            return Err(refused());
        };
        if *event == CollectionEvent::ItemDeleted || action.event().new_item.is_none() {
            return Err(refused());
        }
        let RoutineAction::UpdateProperties { set, .. } = &action.definition().action else {
            return Err(refused());
        };
        if set.is_empty() {
            return Err(refused());
        }
        let owner = resolve_owner(
            &space.project,
            &space.space,
            &space.space_id,
            &admission.owner.owner_path,
            RoutineOwnerInputKind::CollectionDirectory,
        )?;
        if owner.descriptor != admission.owner || owner.index_key != space.key {
            return Err(refused());
        }
        ensure_path_in_space(&space.space, entry_path)?;
        let target = resolve_page_target(&space.space, entry_path)
            .map_err(|error| AppError::General(error.to_string()))?;
        // The event uses the index's disk-relative path. Do not retarget
        // it through a replacement alias into an unrelated entry.
        if target.path != entry_path.replace('\\', "/")
            || !target.absolute.starts_with(&owner.owner_root)
            || !resolve_markdown_identity_for_path(&space.space, &target.path, false)
                .map_err(|error| AppError::General(error.to_string()))?
                .is_collection_item()
        {
            return Err(refused());
        }
        let (_, collection) = resolve_collection_schema_result(
            space.space.to_str().ok_or_else(refused)?,
            &target.path,
        )?
        .ok_or_else(refused)?;
        if collection.to_string_lossy().replace('\\', "/") != owner.descriptor.owner_path
            || space.space.join(collection).canonicalize()? != owner.owner_root
        {
            return Err(refused());
        }
        // Use the existing scoped index/observation owner; an absent or
        // retargeted registered child cache is not a new writer to invent.
        let index_dir = self.runtime.index().dir_for_key(&space.key).await?;
        if index_dir.canonicalize()? != space.space {
            return Err(refused());
        }
        let owner_key =
            LocalOwner::physical_directory_key(&owner.owner_root).map_err(|_| refused())?;
        Ok(LiveEntry {
            path: target.path,
            owner_key,
        })
    }

    async fn verify_before_mutation(
        &self,
        space: &PropertySpace,
        live: &LiveEntry,
        permit: &PermittedPropertyAction,
    ) -> Result<(), PropertyActionError> {
        let pool = self.checked_pool(space).await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if !self.current_selection_before_action() {
            return Err(PropertyActionError::Unavailable);
        }
        if !verify_permitted_property_action(&pool, permit, self.execution_owner()).await?
            || self
                .live_entry(space, permit.action())
                .await
                .map_err(|_| PropertyActionError::Unavailable)?
                != *live
        {
            return Err(PropertyActionError::Unavailable);
        }
        self.verify_retained().await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if !self.current_selection_before_action() {
            return Err(PropertyActionError::Unavailable);
        }
        Ok(())
    }

    async fn fail_before_action(
        &self,
        space: &PropertySpace,
        action: PropertyAdmission,
        detail: &str,
    ) -> Result<RoutineRunTerminalStatus, PropertyActionError> {
        let pool = self.checked_pool(space).await?;
        match action {
            PropertyAdmission::Ordinary(action) => require_settlement(
                fail_admitted_property_action(
                    &pool,
                    *action,
                    self.execution_owner(),
                    Utc::now(),
                    detail,
                )
                .await?,
            )?,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            PropertyAdmission::Marked(action) => {
                let retained = self.retained.ok_or(PropertyActionError::Unavailable)?;
                self.owner
                    .settle_marked_property_action(
                        self.host,
                        self.lease,
                        self.runtime,
                        retained
                            .marker
                            .as_ref()
                            .ok_or(PropertyActionError::Unavailable)?,
                        MarkedPropertySettlement::BeforeAction { action, detail },
                        retained.repository(),
                        || self.current_retained(),
                    )
                    .await?;
                retained.release()?;
            }
        }
        Ok(RoutineRunTerminalStatus::Failed)
    }
}

fn require_settlement(result: RoutineRunChangeResult) -> Result<(), PropertyActionError> {
    if result == RoutineRunChangeResult::Applied {
        Ok(())
    } else {
        Err(PropertyActionError::SettlementUnconfirmed)
    }
}

/// Execute the exact accepted Runtime event action in the host's existing
/// verified operational store. The address and run id are store locators;
/// mutation data and Collection target come only from its durable admission.
/// The authorizer receives the existing Page plan's entire touched-set.
pub async fn execute_admitted_property_action<E, F, Fut>(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    runtime: &ProjectRuntime,
    project: &ProjectAddress,
    space_id: Option<&str>,
    run_id: &str,
    nonces: &WriteNonceRegistry,
    git_dates: Option<&E>,
    authorize: F,
) -> Result<RoutineRunTerminalStatus, PropertyActionError>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let source = AcceptingSource {
        host,
        owner,
        lease,
        runtime,
        address: project,
        space_id,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        retained: None,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        unmarked_run_id: Some(run_id),
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        read_boot: &|| observe_local_boot_session(host),
    };
    let space = source.observe_space()?;
    let pool = source.checked_pool(&space).await?;
    let action = read_admitted_property_action(&pool, run_id, source.execution_owner())
        .await?
        .filter(|action| source.belongs(&space, action))
        .ok_or(PropertyActionError::Unavailable)?;
    // A marker precedes the committed row. Recheck after the read too:
    // a row admitted while the ordinary reader waited must not inherit
    // the absent marker observation made before the read.
    source.verify_retained().await?;
    execute_property_action_on(
        source,
        space,
        PropertyAdmission::Ordinary(Box::new(action)),
        nonces,
        git_dates,
        authorize,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        None,
    )
    .await
}

async fn execute_property_action_on<E, F, Fut>(
    source: AcceptingSource<'_>,
    space: PropertySpace,
    action: PropertyAdmission,
    nonces: &WriteNonceRegistry,
    git_dates: Option<&E>,
    authorize: F,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))] git: Option<&GitService>,
) -> Result<RoutineRunTerminalStatus, PropertyActionError>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let runtime = source.runtime;
    let live = match source.live_entry(&space, action.action()).await {
        Ok(live) => live,
        Err(error) => {
            return source
                .fail_before_action(&space, action, &error.to_string())
                .await;
        }
    };
    // A new physical observation before the single, committed permit.
    let pool = source.checked_pool(&space).await?;
    if source
        .live_entry(&space, action.action())
        .await
        .map_err(|_| PropertyActionError::Unavailable)?
        != live
    {
        return Err(PropertyActionError::Unavailable);
    }
    let permit = match action {
        PropertyAdmission::Ordinary(action) => {
            permit_admitted_property_action(&pool, *action, source.execution_owner()).await?
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        PropertyAdmission::Marked(action) => {
            let retained = source.retained.ok_or(PropertyActionError::Unavailable)?;
            source
                .owner
                .permit_marked_property_action(
                    source.host,
                    source.lease,
                    runtime,
                    retained
                        .marker
                        .as_ref()
                        .ok_or(PropertyActionError::Unavailable)?,
                    *action,
                    retained.repository(),
                    || source.current_retained() && source.current_selection_before_action(),
                )
                .await?
        }
    }
    .ok_or(PropertyActionError::Unavailable)?;
    // Only our successful one-use permit allows entry into the Page owner;
    // a committed-but-lost response cannot be reconstructed by a retry.
    source
        .verify_before_mutation(&space, &live, &permit)
        .await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(git) = git {
        let current = source
            .retained
            .and_then(|retained| retained.current.as_ref())
            .ok_or(PropertyActionError::Unavailable)?;
        // The exact action gate has committed. Only now prepare/begin its
        // own ordinary Routine group; stale pre-permit handoffs cannot
        // close unrelated versions just by requesting execution.
        let (key, work) = match git.routine_began(current.selection.repository()).await {
            Ok(turn) => turn,
            Err(refusal) => {
                // The Page owner was never entered. A definite refusal
                // uses the existing permitted failure settlement, not a
                // new action attempt or an invented execution scope.
                source
                    .verify_before_mutation(&space, &live, &permit)
                    .await?;
                return settle_property_execution(
                    source,
                    space,
                    permit,
                    RoutineRunTerminalStatus::Failed,
                    Some(refusal.to_string()),
                )
                .await;
            }
        };
        let claim = Arc::new(source.lease.clone());
        let action = Box::pin(async {
            // Git preparation may have awaited on the repository. Recheck
            // the same source/DB/event/permit/access immediately afterwards.
            source
                .verify_before_mutation(&space, &live, &permit)
                .await?;
            execute_permitted_property(source, space, live, permit, nonces, git_dates, authorize)
                .await
        });
        let result = crate::identity::scope_version_work(work, action).await;
        // The synchronous Page effect future has returned. The same Git
        // period may end even when exact settlement/clearance is unknown;
        // that result never proves marker release. Retain the original
        // physical claim through the asynchronous ordinary group close.
        git.end_turn_later_holding(key, Some(claim));
        return result;
    }
    Box::pin(execute_permitted_property(
        source, space, live, permit, nonces, git_dates, authorize,
    ))
    .await
}

async fn execute_permitted_property<E, F, Fut>(
    source: AcceptingSource<'_>,
    space: PropertySpace,
    live: LiveEntry,
    permit: PermittedPropertyAction,
    nonces: &WriteNonceRegistry,
    git_dates: Option<&E>,
    authorize: F,
) -> Result<RoutineRunTerminalStatus, PropertyActionError>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let runtime = source.runtime;
    let run_id = permit.action().record().routine_run_id.clone();
    let RoutineAction::UpdateProperties { set, .. } = &permit.action().definition().action else {
        return Err(PropertyActionError::Unavailable);
    };
    let project_path = space
        .project
        .to_str()
        .ok_or(PropertyActionError::Unavailable)?;
    let space_path = space
        .space
        .to_str()
        .ok_or(PropertyActionError::Unavailable)?;
    let mutation = update_for_routine(
        PageFieldUpdate {
            space: space_path,
            path: &live.path,
            project: Some(project_path),
            values: set,
            intent: ItemFieldBatchIntent::Routine,
        },
        PageRuntime {
            index: runtime.index(),
            updates: runtime.index_updates(),
            nonces,
            git_dates,
        },
        &run_id,
        |paths| {
            let (source, space, live, permit, authorize) =
                (&source, &space, &live, &permit, &authorize);
            async move {
                source.verify_before_mutation(space, live, permit).await?;
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                if source
                    .retained
                    .and_then(|r| r.current.as_ref())
                    .is_some_and(|current| !current.selection.matches_mutation_paths(&paths))
                {
                    return Err(PropertyActionError::Unavailable);
                }
                let authorized = authorize(paths)
                    .await
                    .map_err(PropertyActionError::Mutation)?;
                // The host may have awaited authorization. Recheck the
                // actual source and committed permit at the Page write cut.
                source.verify_before_mutation(space, live, permit).await?;
                Ok::<_, PropertyActionError>(authorized)
            }
        },
        || Box::pin(source.verify_before_mutation(&space, &live, &permit)),
    )
    .await;
    let (status, failure) = match mutation {
        Ok(_) => (RoutineRunTerminalStatus::Done, None),
        Err(PropertyActionError::Mutation(error)) => {
            (RoutineRunTerminalStatus::Failed, Some(error.to_string()))
        }
        Err(unknown) => return Err(unknown),
    };
    settle_property_execution(source, space, permit, status, failure).await
}

async fn settle_property_execution(
    source: AcceptingSource<'_>,
    space: PropertySpace,
    permit: PermittedPropertyAction,
    status: RoutineRunTerminalStatus,
    failure: Option<String>,
) -> Result<RoutineRunTerminalStatus, PropertyActionError> {
    // Do not settle a replacement/unknown store on the strength of a
    // previous success or failure. No mutation is retried in either case.
    let pool = source.checked_pool(&space).await?;
    let outcome = match failure.as_deref() {
        None => Ok(()),
        Some(error) => Err(error),
    };
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(retained) = source.retained
        && retained.marker.is_some()
    {
        source
            .owner
            .settle_marked_property_action(
                source.host,
                source.lease,
                source.runtime,
                retained
                    .marker
                    .as_ref()
                    .ok_or(PropertyActionError::Unavailable)?,
                MarkedPropertySettlement::Permitted {
                    permit: Box::new(permit),
                    outcome,
                },
                retained.repository(),
                || source.current_retained(),
            )
            .await?;
        retained.release()?;
        return Ok(status);
    }
    require_settlement(
        settle_permitted_property_action(
            &pool,
            permit,
            source.execution_owner(),
            Utc::now(),
            outcome,
        )
        .await?,
    )?;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};
    use svode_core::{
        git::cli::GitCli,
        index::update::publish_path_with_origin,
        project::registry,
        routines::{
            automatic_admission::{
                AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination,
                admit_local_automatic, permit_automatic_action,
            },
            model::{
                CollectionEventOrigin, CollectionEventSourceKind, EventMatch, ResolvedRoutineOwner,
                RoutineActionTarget, RoutineDefinition, RoutineExecutionAgent, RoutineItem,
                RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission, RoutineRunInitiator,
                RoutineRunReasonCode, RoutineTrigger,
            },
            observation::{CollectionEventPayload, read_snapshot},
            operational::{
                DefinitionRow, NewAdmittedRoutineRun, read_run_by_id, replace_owner_snapshot,
            },
            parser::execution_fingerprint,
        },
    };

    struct NoEffects;
    impl crate::project_runtime::ProjectHost for NoEffects {
        async fn repair_project(&self, _: &Path) {}
        async fn repair_scope(&self, _: &Path, _: &Path) {}
        async fn release_index_keys(&self, _: Vec<IndexKey>) {}
        async fn space_unready(&self, _: IndexKey) {}
        fn publish(&self, _: crate::signals::ProjectSignal) {}
        fn commit_creations(&self, _: &Path) {}
    }

    struct Fixture {
        project: PathBuf,
        host: Arc<RuntimeHost>,
        owner: LocalOwner,
        claim: ProjectLease,
        runtime: ProjectRuntime,
        address: ProjectAddress,
        pool: SqlitePool,
        nonces: WriteNonceRegistry,
        #[cfg(windows)]
        startup_lifecycle: Option<Lifecycle>,
        _root: tempfile::TempDir,
    }

    struct SeededAction {
        definition: RoutineDefinition,
        admission: RoutineRunAdmission,
        fingerprint: String,
        now: chrono::DateTime<Utc>,
    }

    impl SeededAction {
        fn run<'a>(&'a self, run_id: &'a str) -> NewAdmittedRoutineRun<'a> {
            NewAdmittedRoutineRun {
                routine_run_id: run_id,
                routine_id: "executing",
                definition_fingerprint: &self.fingerprint,
                definition: &self.definition,
                admission: &self.admission,
                operation_key: None,
                launch_id: None,
                accepted_at: self.now,
            }
        }
        fn coordination() -> AutomaticCoordination {
            AutomaticCoordination::Event {
                queue_key: "queue".into(),
                event_key: "event".into(),
            }
        }
        fn expires(&self) -> chrono::DateTime<Utc> {
            self.now + chrono::Duration::minutes(1)
        }
    }

    impl Fixture {
        async fn new() -> Self {
            Self::new_with_remote(None).await
        }

        async fn new_with_remote(remote: Option<&Path>) -> Self {
            Self::new_inner(remote, cfg!(windows) && remote.is_some()).await
        }

        #[cfg(windows)]
        async fn new_protected_windows() -> Self {
            Self::new_inner(None, true).await
        }

        async fn new_inner(remote: Option<&Path>, _protected_startup: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            // Real independent local clone; no cross-filesystem relocation
            // of a Git directory or provider/network is needed.
            let mut git = std::process::Command::new("git");
            if let Some(remote) = remote {
                git.args(["clone", "--no-hardlinks", "-q"])
                    .arg(remote)
                    .arg(&project);
            } else {
                git.args(["init", "-q"]).arg(&project);
            }
            assert!(git.status().unwrap().success());
            fs::create_dir_all(project.join(".svode")).unwrap();
            fs::write(project.join(".svode/config.json"), r#"{"name":"Project"}"#).unwrap();
            fs::create_dir(project.join("tasks")).unwrap();
            fs::create_dir(project.join("people")).unwrap();
            fs::write(project.join("tasks/schema.yaml"),
                "columns:\n  - name: Person\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\n  - { name: completed_at, type: date }\n  - { name: note, type: text }\n  - { name: reviewed, type: boolean }\nviews: []\n").unwrap();
            fs::write(project.join("people/schema.yaml"),
                "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: Person\nviews: []\n").unwrap();
            fs::write(
                project.join("tasks/Item.md"),
                "---\ntitle: Item\nnote: old\nreviewed: false\n---\nBody\n",
            )
            .unwrap();
            fs::write(
                project.join("people/Person.md"),
                "---\ntitle: Person\n---\nPerson\n",
            )
            .unwrap();
            let project = project.canonicalize().unwrap();
            let config = root.path().join("config");
            let host = Arc::new(RuntimeHost::open(&config).unwrap());
            let id = registry::register(&config, &project).unwrap();
            let address = host.local_project_address(id);
            #[cfg(windows)]
            let startup_lock = if _protected_startup {
                let fixture_storage = RoutineStoreState::new();
                let pool = fixture_storage
                    .get_or_create(&IndexKey::Root(project.clone()), &project)
                    .await
                    .unwrap();
                drop(pool);
                fixture_storage.close_all().await;
                Some(crate::local::lock_startup(&config).await.unwrap())
            } else {
                None
            };
            let owner = LocalOwner::elect_for_test(&host).unwrap();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            owner
                .initialize_fresh_routine_discovery_for_test(&host)
                .unwrap();
            let claim = owner.claim_project(&project).unwrap();
            #[cfg(unix)]
            let runtime = ProjectRuntime::prepared_routines();
            #[cfg(windows)]
            let (runtime, startup_lifecycle) = if let Some(startup) = startup_lock {
                let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
                    host.clone(),
                    owner.clone(),
                    Self::fixture_guarantees(),
                )
                .unwrap();
                runtime
                    .initialize_fresh_routine_discovery_for_test(&lifecycle, &startup)
                    .await
                    .unwrap();
                drop(startup);
                let report = runtime
                    .recover_complete_startup(&Default::default(), None)
                    .await
                    .unwrap();
                assert_eq!(
                    report.state,
                    crate::project_runtime::StartupRecoveryState::Clean
                );
                (runtime, Some(lifecycle))
            } else {
                (ProjectRuntime::prepared_routines(), None)
            };
            runtime
                .open_claimed_project(&NoEffects, &project, claim.clone())
                .await
                .unwrap();
            runtime.await_index_tasks().await;
            let key = IndexKey::Root(project.clone());
            let pool = runtime
                .routines()
                .reopen_current_verified(&key, &project)
                .await
                .unwrap();
            for collection in ["tasks", "people"] {
                svode_core::routines::authority::set_key(
                    &project,
                    &ResolvedRoutineOwner::indexed_collection_identity(&key, collection),
                    true,
                )
                .unwrap();
            }
            Self {
                _root: root,
                project,
                host,
                owner,
                claim,
                runtime,
                address,
                pool,
                nonces: WriteNonceRegistry::new(),
                #[cfg(windows)]
                startup_lifecycle,
            }
        }

        fn writer(&self) -> RoutineExecutionOwner {
            RoutineExecutionOwner {
                machine_id: self.host.identity().machine.id,
                instance_id: self.host.identity().instance_id,
            }
        }

        async fn seed(
            &self,
            fields: BTreeMap<String, Value>,
            event: CollectionEvent,
        ) -> SeededAction {
            let definition = RoutineDefinition {
                name: Some("Property action".into()),
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Event {
                    event,
                    match_: None,
                },
                action: RoutineAction::UpdateProperties {
                    target: RoutineActionTarget::TriggerItem,
                    set: fields,
                },
                body: String::new(),
            };
            let fingerprint = execution_fingerprint(&definition);
            let mut transaction = self.pool.begin().await.unwrap();
            let item = read_snapshot(&mut transaction, "tasks/Item.md")
                .await
                .unwrap()
                .expect("actual baseline item");
            let now = Utc::now();
            let payload = CollectionEventPayload {
                repository_path: item.repository_path.clone(),
                collection_path: item.collection_path.clone(),
                item_path: item.item_path.clone(),
                event_type: event.as_str().into(),
                property_key: None,
                old_value: None,
                new_value: None,
                old_item: (event == CollectionEvent::ItemDeleted).then_some(item.clone()),
                new_item: (event != CollectionEvent::ItemDeleted).then_some(item),
                observed_at: now.to_rfc3339(),
                source_kind: "managed".into(),
                origin: Some("managed".into()),
                routine_run_id: None,
                lineage_depth: 0,
                execution_run_id: None,
            };
            sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES ('queue','event','tasks','executing',?,?, 'tasks/Item.md',?,?, 'pending')")
                .bind(&fingerprint).bind(event.as_str()).bind(serde_json::to_string(&payload).unwrap())
                .bind(now.to_rfc3339()).execute(&mut *transaction).await.unwrap();
            transaction.commit().await.unwrap();
            let admission = RoutineRunAdmission {
                project_id: self.address.project_id.clone(),
                owner: RoutineOwnerDescriptor {
                    kind: RoutineOwnerKind::Collection,
                    space_id: "root".into(),
                    owner_path: "tasks".into(),
                },
                executor: RoutineExecutionAgent::Runtime,
                trigger: RoutineExecutionTrigger::Event {
                    event,
                    entry_path: "tasks/Item.md".into(),
                },
                initiator: RoutineRunInitiator::Automatic {
                    participant_id: self.host.identity().owner().participant_id,
                },
                runtime: self.writer(),
                manual_request: None,
                boot_witness: None,
                execution_scope_id: None,
                property_owner_boot_witness: None,
            };
            SeededAction {
                definition,
                admission,
                fingerprint,
                now,
            }
        }

        async fn admit(&self, fields: BTreeMap<String, Value>, event: CollectionEvent) {
            let seed = self.seed(fields, event).await;
            let request = AutomaticAdmission::new(
                "fixture-repo",
                SeededAction::coordination(),
                seed.run("run"),
            )
            .unwrap();
            assert!(matches!(
                admit_local_automatic(&self.pool, &request, seed.expires())
                    .await
                    .unwrap(),
                AutomaticAdmitResult::Admitted(_)
            ));
        }

        #[cfg(any(unix, windows))]
        fn fixture_guarantees() -> crate::lifecycle::Guarantees {
            use crate::lifecycle::{
                BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode,
                Supervisor,
            };
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            }
        }

        #[cfg(any(unix, windows))]
        fn lifecycle(&self) -> Lifecycle {
            #[cfg(windows)]
            if let Some(lifecycle) = &self.startup_lifecycle {
                return lifecycle.clone();
            }
            Lifecycle::new(self.host.identity().instance_id, Self::fixture_guarantees())
        }

        #[cfg(any(unix, windows))]
        fn work_address(&self) -> RequestAddress {
            RequestAddress::Space {
                project: self.address.clone(),
                space_id: None,
            }
        }

        #[cfg(any(unix, windows))]
        fn work(&self, lifecycle: &Lifecycle) -> WorkLease {
            lifecycle
                .admit(Work::Operation {
                    operation: PROPERTY_ACTION_WORK_OPERATION.into(),
                    address: self.work_address(),
                })
                .unwrap()
        }

        #[cfg(any(unix, windows))]
        async fn prepared(
            &self,
            lifecycle: &Lifecycle,
            work: &WorkLease,
            seed: &SeededAction,
            id: &str,
            repo: &str,
        ) -> Result<PreparedPropertyAdmissionResult, PropertyActionError> {
            admit_prepared_local_property_action(
                &self.host,
                &self.owner,
                &self.claim,
                &self.runtime,
                lifecycle,
                work,
                &self.address,
                None,
                seed.run(id),
                repo,
                SeededAction::coordination(),
                seed.expires(),
            )
            .await
        }

        #[cfg(any(unix, windows))]
        async fn admit_prepared(
            &self,
            lifecycle: &Lifecycle,
            work: &WorkLease,
            seed: &SeededAction,
        ) -> Box<AdmittedPreparedPropertyExecution<'static>> {
            let PreparedPropertyAdmissionResult::Admitted(execution) = self
                .prepared(lifecycle, work, seed, "run", "fixture-repo")
                .await
                .unwrap()
            else {
                panic!("expected actual marked admission")
            };
            execution
        }

        #[cfg(any(unix, windows))]
        fn markers(&self) -> Vec<RoutineDiscoveryMarker> {
            self.owner.routine_discovery_inventory(&self.host).unwrap()
        }

        #[cfg(any(unix, windows))]
        async fn execute_prepared<F, Fut>(
            &self,
            execution: Box<AdmittedPreparedPropertyExecution<'_>>,
            authorize: F,
        ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
        where
            F: Fn(Vec<PathBuf>) -> Fut,
            Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
        {
            execution
                .execute::<GitCli, _, _>(
                    &self.host,
                    &self.owner,
                    &self.claim,
                    &self.runtime,
                    &self.address,
                    None,
                    &self.nonces,
                    None,
                    authorize,
                )
                .await
        }

        #[cfg(any(unix, windows))]
        fn assert_fenced(&self, lifecycle: &Lifecycle) {
            assert!(lifecycle.has_pending_work());
            assert!(!lifecycle.stop_if_idle());
            assert!(!lifecycle.stop_for_update(Some(&lifecycle.status().confirmation)));
            // Update uses the very same request_stop transaction; its
            // exact current confirmation still cannot interrupt this Work.
            assert!(matches!(
                lifecycle.begin_project_retirement(self.address.clone(), &self.project),
                Err(AppError::ProjectLiveWork { .. })
            ));
        }

        async fn observe_next_event(&self, collection: &str, routine_id: &str, field: &str) {
            let definition = RoutineDefinition {
                name: Some("Observer".into()),
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Event {
                    event: CollectionEvent::FieldChanged,
                    match_: Some(EventMatch {
                        field: field.into(),
                        from: None,
                        to: None,
                    }),
                },
                action: RoutineAction::RunAgent {
                    executor: "actor".into(),
                },
                body: "Observe".into(),
            };
            let fingerprint = execution_fingerprint(&definition);
            let row = RoutineItem {
                routine_id: Some(routine_id.into()),
                portable_id: None,
                filename: "Observer.md".into(),
                path: ".routines/Observer.md".into(),
                name: "Observer".into(),
                name_conflict: None,
                description: None,
                enabled: Some(true),
                trigger_type: None,
                trigger_summary: None,
                action_type: None,
                action_summary: None,
                executor: None,
                last_run_at: None,
                last_run_origin: None,
                next_run_at: None,
                last_run: None,
                fingerprint: fingerprint.clone(),
                execution_fingerprint: fingerprint.clone(),
                definition: Some(definition),
                diagnostics: vec![],
            };
            replace_owner_snapshot(
                &self.pool,
                collection,
                true,
                &Utc::now().to_rfc3339(),
                &[DefinitionRow {
                    routine_id: routine_id.into(),
                    fingerprint,
                    row_json: serde_json::to_string(&row).unwrap(),
                }],
            )
            .await
            .unwrap();
        }

        async fn execute<F, Fut>(
            &self,
            authorize: F,
        ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
        where
            F: Fn(Vec<PathBuf>) -> Fut,
            Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
        {
            execute_admitted_property_action::<GitCli, _, _>(
                &self.host,
                &self.owner,
                &self.claim,
                &self.runtime,
                &self.address,
                None,
                "run",
                &self.nonces,
                None,
                authorize,
            )
            .await
        }

        async fn assert_history(
            &self,
            status: RoutineRunTerminalStatus,
            reason: Option<RoutineRunReasonCode>,
            queue: &str,
        ) {
            let record = read_run_by_id(&self.pool, "run").await.unwrap().unwrap();
            assert_eq!(record.terminal_status, Some(status));
            assert_eq!(record.reason_code, reason);
            assert_eq!(
                record.launch,
                svode_core::routines::model::RoutineRunLaunch::Runtime
            );
            assert!(
                record.source_session_id.is_none()
                    && record.agent_session_id.is_empty()
                    && record.first_prompt_at.is_none()
            );
            assert!(record.execution_scope.is_none());
            assert_eq!(
                sqlx::query_scalar::<_, String>(
                    "SELECT state FROM routine_event_queue WHERE queue_key='queue'"
                )
                .fetch_one(&self.pool)
                .await
                .unwrap(),
                queue
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_runs")
                    .fetch_one(&self.pool)
                    .await
                    .unwrap(),
                1
            );
        }
    }

    fn fields() -> BTreeMap<String, Value> {
        [
            ("Person".into(), json!("Person.md")),
            ("completed_at".into(), json!("{{date}}")),
            ("note".into(), Value::Null),
            ("reviewed".into(), json!(true)),
        ]
        .into()
    }

    #[tokio::test]
    async fn actual_property_action_applies_once_and_publishes_exact_origin() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        fixture
            .observe_next_event("tasks", "observer", "reviewed")
            .await;
        fixture
            .observe_next_event("people", "inverse-observer", "Tasks")
            .await;
        let paths = Mutex::new(Vec::<PathBuf>::new());
        let result = fixture
            .execute(|authorized| {
                paths.lock().unwrap().extend(authorized.clone());
                std::future::ready(Ok(authorized))
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        let touched = paths.into_inner().unwrap();
        assert!(
            touched.contains(&fixture.project.join("tasks/Item.md")),
            "{touched:?}"
        );
        assert!(
            touched.contains(&fixture.project.join("people/Person.md")),
            "{touched:?}"
        );
        let item = fs::read_to_string(fixture.project.join("tasks/Item.md")).unwrap();
        assert!(
            item.contains("reviewed: true")
                && !item.contains("note: old")
                && !item.contains("{{date}}")
                && item.contains(
                    &chrono::Local::now()
                        .date_naive()
                        .format("%Y-%m-%d")
                        .to_string()
                )
                && item.contains("Body"),
            "{item}"
        );
        let inverse = fs::read_to_string(fixture.project.join("people/Person.md")).unwrap();
        assert!(inverse.contains("Item.md"), "{inverse}");
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;

        let pending = sqlx::query_scalar::<_,String>("SELECT payload_json FROM routine_event_queue WHERE routine_id IN ('observer','inverse-observer') AND state='pending'").fetch_all(&fixture.pool).await.unwrap();
        assert_eq!(pending.len(), 2);
        for payload in pending {
            let payload: CollectionEventPayload = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload.origin.as_deref(), Some("routine_update_properties"));
            assert_eq!(payload.routine_run_id.as_deref(), Some("run"));
            assert_eq!(payload.lineage_depth, 1);
        }
        // The actual main-source nonce is installed under publication, and
        // a watcher echo uses the same existing targeted observer. It
        // cannot queue the already directly observed change again.
        for path in ["tasks/Item.md", "people/Person.md"] {
            let metadata = fixture
                .nonces
                .take_metadata(&fixture.project.join(path))
                .unwrap();
            assert_eq!(metadata.origin, "routine_update_properties");
            assert_eq!(metadata.routine_run_id.as_deref(), Some("run"));
            publish_path_with_origin::<GitCli>(
                fixture.runtime.index(),
                fixture.runtime.index_updates(),
                None,
                &fixture.project,
                &fixture.project.join(path),
                CollectionEventOrigin {
                    source_kind: CollectionEventSourceKind::Managed,
                    origin: Some(metadata.origin),
                    routine_run_id: metadata.routine_run_id,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM routine_event_queue WHERE routine_id IN ('observer','inverse-observer')"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            2
        );
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("tasks/Item.md")).unwrap(),
            item
        );
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;
    }

    #[tokio::test]
    async fn actual_property_action_refusal_rolls_back_and_settles_failed() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let item = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let inverse = fs::read(fixture.project.join("people/Person.md")).unwrap();
        let result = fixture
            .execute(|paths| {
                assert!(paths.contains(&fixture.project.join("people/Person.md")));
                std::future::ready(Err(AppError::General("fixture refusal".into())))
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        fixture
            .assert_history(result, Some(RoutineRunReasonCode::ActionError), "failed")
            .await;
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            item
        );
        assert_eq!(
            fs::read(fixture.project.join("people/Person.md")).unwrap(),
            inverse
        );
        assert!(
            fixture
                .nonces
                .take_metadata(&fixture.project.join("tasks/Item.md"))
                .is_none()
        );
        assert!(
            fixture
                .execute(|paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn actual_property_action_never_recreates_lost_permit_or_deleted_entry() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        assert!(
            permit_automatic_action(&fixture.pool, "run", fixture.writer())
                .await
                .unwrap()
        );
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert!(
            read_run_by_id(&fixture.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM routine_event_queue WHERE queue_key='queue'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "active"
        );

        let deleted = Fixture::new().await;
        deleted.admit(fields(), CollectionEvent::ItemCreated).await;
        fs::remove_file(deleted.project.join("tasks/Item.md")).unwrap();
        let result = deleted
            .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        deleted
            .assert_history(result, Some(RoutineRunReasonCode::DispatchFailed), "failed")
            .await;
        assert!(!deleted.project.join("tasks/Item.md").exists());

        let deleted_event = Fixture::new().await;
        deleted_event
            .admit(fields(), CollectionEvent::ItemDeleted)
            .await;
        let result = deleted_event
            .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        deleted_event
            .assert_history(result, Some(RoutineRunReasonCode::DispatchFailed), "failed")
            .await;
    }

    #[tokio::test]
    async fn actual_property_action_refuses_changed_event_and_unknown_post_permit_evidence() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let expected = read_admitted_property_action(&fixture.pool, "run", fixture.writer())
            .await
            .unwrap()
            .unwrap();
        let original = sqlx::query_scalar::<_, String>(
            "SELECT payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        let changed = format!("{original} ");
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(&changed)
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert!(
            permit_admitted_property_action(&fixture.pool, expected, fixture.writer())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "admitted"
        );
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(&original)
            .execute(&fixture.pool)
            .await
            .unwrap();
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let inverse = fs::read(fixture.project.join("people/Person.md")).unwrap();
        let result = fixture
            .execute(|paths| {
                let (pool, changed) = (&fixture.pool, &changed);
                async move {
                    // Authorization awaited while exact accepted evidence changed.
                    sqlx::query(
                        "UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'",
                    )
                    .bind(changed)
                    .execute(pool)
                    .await
                    .unwrap();
                    Ok(paths)
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert_eq!(
            fs::read(fixture.project.join("people/Person.md")).unwrap(),
            inverse
        );
        assert!(
            read_run_by_id(&fixture.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "action_permitted"
        );
        assert!(
            fixture
                .execute(|paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn actual_property_action_rejects_foreign_claim_and_payload_repository() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let other = Fixture::new().await;
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let result = execute_admitted_property_action::<GitCli, _, _>(
            &fixture.host,
            &fixture.owner,
            &other.claim,
            &fixture.runtime,
            &fixture.address,
            None,
            "run",
            &fixture.nonces,
            None,
            |_| std::future::ready(Err(AppError::General("must not dispatch".into()))),
        )
        .await;
        assert!(result.is_err());
        let unowned = ProjectRuntime::prepared_routines();
        let result = execute_admitted_property_action::<GitCli, _, _>(
            &fixture.host,
            &fixture.owner,
            &fixture.claim,
            &unowned,
            &fixture.address,
            None,
            "run",
            &fixture.nonces,
            None,
            |_| std::future::ready(Err(AppError::General("must not dispatch".into()))),
        )
        .await;
        assert!(result.is_err());
        let raw = sqlx::query_scalar::<_, String>(
            "SELECT payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        let mut payload: CollectionEventPayload = serde_json::from_str(&raw).unwrap();
        payload.repository_path = other.project.to_string_lossy().into_owned();
        payload.new_item.as_mut().unwrap().repository_path = payload.repository_path.clone();
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(serde_json::to_string(&payload).unwrap())
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "admitted"
        );
    }

    #[tokio::test]
    async fn actual_property_action_competing_claims_dispatch_only_one_mutation() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let one = || {
            fixture.execute(|paths| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(paths))
            })
        };
        let (a, b) = tokio::join!(one(), one());
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_actual_effect_and_terminal_clear_exact_operation() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let before = lifecycle.status();
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        assert_ne!(lifecycle.status().confirmation, before.confirmation);
        assert_eq!(lifecycle.status().work, before.work);
        assert_eq!(f.markers().len(), 1);
        assert_eq!(f.markers()[0].execution_scope_id(), None);
        assert!(
            execution
                .record()
                .admission
                .as_ref()
                .unwrap()
                .boot_witness
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "admitted"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            1
        );
        f.assert_fenced(&lifecycle);
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let result = f.execute_prepared(execution, |paths| { let (f, lifecycle, old) = (&f, &lifecycle, &old); async move {
            f.assert_fenced(lifecycle);
            assert_eq!(f.markers().len(), 1);
            assert_eq!(sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'").fetch_one(&f.pool).await.unwrap(), "action_permitted");
            assert_eq!(&fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            assert!(paths.contains(&f.project.join("tasks/Item.md")));
            assert!(paths.contains(&f.project.join("people/Person.md")));
            Ok(paths)
        }}).await.unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        f.assert_history(result, None, "completed").await;
        let item = fs::read_to_string(f.project.join("tasks/Item.md")).unwrap();
        assert!(item.contains("reviewed: true") && item.contains("Body"));
        assert!(
            fs::read_to_string(f.project.join("people/Person.md"))
                .unwrap()
                .contains("Item.md")
        );
        assert_eq!(
            f.nonces
                .take_metadata(&f.project.join("tasks/Item.md"))
                .unwrap()
                .routine_run_id
                .as_deref(),
            Some("run")
        );
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
        let duplicate = f.work(&lifecycle);
        let PreparedPropertyAdmissionResult::Refused {
            result: AutomaticAdmitResult::Consumed,
            never_started_cleared: true,
        } = f
            .prepared(&lifecycle, &duplicate, &seed, "distinct", "fixture-repo")
            .await
            .unwrap()
        else {
            panic!("exact no-effect consumption")
        };
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
        assert_eq!(
            fs::read_to_string(f.project.join("tasks/Item.md")).unwrap(),
            item
        );
        drop(work);
        drop(duplicate);
        assert!(
            lifecycle
                .begin_project_retirement(f.address.clone(), &f.project)
                .is_ok()
        );
        assert!(lifecycle.stop_if_idle());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_definite_refusal_and_before_action_failure_clear() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let result = f
            .execute_prepared(execution, |_| {
                f.assert_fenced(&lifecycle);
                std::future::ready(Err(AppError::General("refused".into())))
            })
            .await
            .unwrap();
        f.assert_history(result, Some(RoutineRunReasonCode::ActionError), "failed")
            .await;
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());

        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        fs::remove_file(f.project.join("tasks/Item.md")).unwrap();
        let result = f
            .execute_prepared(
                execution,
                |_| -> std::future::Ready<Result<Vec<PathBuf>, AppError>> {
                    panic!("missing entry cannot authorize")
                },
            )
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        f.assert_history(result, Some(RoutineRunReasonCode::DispatchFailed), "failed")
            .await;
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_wrong_work_claim_and_dropped_handoff() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let wrong = lifecycle
            .admit(Work::Operation {
                operation: "page_update".into(),
                address: f.work_address(),
            })
            .unwrap();
        assert!(
            f.prepared(&lifecycle, &wrong, &seed, "run", "fixture-repo")
                .await
                .is_err()
        );
        drop(wrong);
        let wrong = lifecycle
            .admit(Work::Operation {
                operation: PROPERTY_ACTION_WORK_OPERATION.into(),
                address: RequestAddress::Project {
                    project: f.address.clone(),
                },
            })
            .unwrap();
        assert!(
            f.prepared(&lifecycle, &wrong, &seed, "run", "fixture-repo")
                .await
                .is_err()
        );
        drop(wrong);
        let observation = lifecycle
            .admit_project_observation(PROPERTY_ACTION_WORK_OPERATION.into(), f.work_address())
            .unwrap();
        assert!(
            f.prepared(&lifecycle, &observation, &seed, "run", "fixture-repo")
                .await
                .is_err()
        );
        drop(observation);
        let maintenance = lifecycle
            .admit_project_maintenance(f.address.clone(), PROPERTY_ACTION_WORK_OPERATION)
            .unwrap();
        assert!(
            f.prepared(&lifecycle, &maintenance, &seed, "run", "fixture-repo")
                .await
                .is_err()
        );
        drop(maintenance);
        let other = Fixture::new().await;
        let work = f.work(&lifecycle);
        assert!(
            admit_prepared_local_property_action(
                &f.host,
                &f.owner,
                &other.claim,
                &f.runtime,
                &lifecycle,
                &work,
                &f.address,
                None,
                seed.run("run"),
                "fixture-repo",
                SeededAction::coordination(),
                seed.expires()
            )
            .await
            .is_err()
        );
        assert!(f.markers().is_empty());
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        drop(execution);
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert!(
            f.execute(|_| std::future::ready(Err(AppError::General("must not run".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "admitted"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_exact_event_and_permit_loss_retain_no_effect() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.origin','changed') WHERE queue_key='queue'").execute(&f.pool).await.unwrap();
        assert!(
            f.execute_prepared(execution, |_| std::future::ready(Err(AppError::General(
                "must not authorize".into()
            ))))
            .await
            .is_err()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "admitted"
        );

        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        assert!(f.execute_prepared(execution, |paths| { let f = &f; async move {
            sqlx::query("UPDATE routine_automatic_admissions SET run_key='other' WHERE routine_run_id='run'").execute(&f.pool).await.unwrap();
            Ok(paths)
        }}).await.is_err());
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_unknown_settlement_keeps_fence_after_real_effect() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        sqlx::query("CREATE TRIGGER lose_settlement BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'fixture lost outcome'); END").execute(&f.pool).await.unwrap();
        assert!(
            f.execute_prepared(execution, |paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        let item = fs::read_to_string(f.project.join("tasks/Item.md")).unwrap();
        assert!(item.contains("reviewed: true"));
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert!(
            f.execute(|_| std::future::ready(Err(AppError::General("must not replay".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.project.join("tasks/Item.md")).unwrap(),
            item
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_stale_distinct_blocked_same_id_and_sql_unknown() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        sqlx::query("UPDATE routine_event_queue SET state='failed' WHERE queue_key='queue'")
            .execute(&f.pool)
            .await
            .unwrap();
        let stale = f.work(&lifecycle);
        assert!(matches!(
            f.prepared(&lifecycle, &stale, &seed, "stale", "fixture-repo")
                .await
                .unwrap(),
            PreparedPropertyAdmissionResult::Refused {
                result: AutomaticAdmitResult::Stale,
                never_started_cleared: true
            }
        ));
        assert!(!lifecycle.has_pending_work());
        assert!(f.markers().is_empty());
        sqlx::query("UPDATE routine_event_queue SET state='pending' WHERE queue_key='queue'")
            .execute(&f.pool)
            .await
            .unwrap();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let blocked = f.work(&lifecycle);
        assert!(matches!(
            f.prepared(&lifecycle, &blocked, &seed, "blocked", "other-key")
                .await
                .unwrap(),
            PreparedPropertyAdmissionResult::Refused {
                result: AutomaticAdmitResult::Blocked,
                never_started_cleared: true
            }
        ));
        assert_eq!(f.markers().len(), 1);
        let same = f.work(&lifecycle);
        assert!(matches!(
            f.prepared(&lifecycle, &same, &seed, "run", "fixture-repo")
                .await
                .unwrap(),
            PreparedPropertyAdmissionResult::Refused {
                result: AutomaticAdmitResult::Consumed,
                never_started_cleared: false
            }
        ));
        assert_eq!(f.markers().len(), 2);
        drop(execution);
        drop(work);
        drop(same);
        f.assert_fenced(&lifecycle);
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        sqlx::query("CREATE TRIGGER fail_claim BEFORE INSERT ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT,'fixture'); END").execute(&f.pool).await.unwrap();
        assert!(
            f.prepared(&lifecycle, &work, &seed, "run", "fixture-repo")
                .await
                .is_err()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            0
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn prepared_property_native_retarget_during_claim_and_authorization_keeps_original_fence()
    {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let writer = f.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (admitted, _) = tokio::join!(
            f.prepared(&lifecycle, &work, &seed, "run", "fixture-repo"),
            async {
                // A marker must exist before admission waits for SQLite, and
                // the original Work must already be uninterruptible.
                let directory = f.host.config_dir().join(".rt");
                let probe = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(directory.join("p"))
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    loop {
                        let marker = fs::read_dir(&directory).unwrap().any(|entry| {
                            entry
                                .unwrap()
                                .file_name()
                                .to_string_lossy()
                                .starts_with("routine-discovery-v1-")
                        });
                        if marker {
                            match probe.try_lock() {
                                Err(std::fs::TryLockError::WouldBlock) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                                    match probe.try_lock() {
                                        Err(std::fs::TryLockError::WouldBlock) => break,
                                        Ok(()) => probe.unlock().unwrap(),
                                        Err(e) => panic!("lock probe failed: {e:?}"),
                                    }
                                }
                                Ok(()) => probe.unlock().unwrap(),
                                Err(e) => panic!("lock probe failed: {e:?}"),
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                f.assert_fenced(&lifecycle);
                // The legacy fixture path must refuse a current marked
                // namespace without blocking behind its SQLite writer.
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(1),
                        f.execute(|_| std::future::ready(Err(AppError::General(
                            "must not authorize".into()
                        ))))
                    )
                    .await
                    .unwrap()
                    .is_err()
                );
                fs::rename(f.project.join("tasks"), f.project.join("former-tasks")).unwrap();
                fs::create_dir(f.project.join("tasks")).unwrap();
                fs::copy(
                    f.project.join("former-tasks/schema.yaml"),
                    f.project.join("tasks/schema.yaml"),
                )
                .unwrap();
                writer.commit().await.unwrap();
            }
        );
        assert!(admitted.is_err());
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());

        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        assert!(
            f.execute_prepared(execution, |paths| {
                let f = &f;
                async move {
                    fs::rename(f.project.join("tasks"), f.project.join("former-tasks")).unwrap();
                    fs::create_dir(f.project.join("tasks")).unwrap();
                    fs::copy(
                        f.project.join("former-tasks/schema.yaml"),
                        f.project.join("tasks/schema.yaml"),
                    )
                    .unwrap();
                    fs::copy(
                        f.project.join("former-tasks/Item.md"),
                        f.project.join("tasks/Item.md"),
                    )
                    .unwrap();
                    Ok(paths)
                }
            })
            .await
            .is_err()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert_eq!(
            fs::read(f.project.join("former-tasks/Item.md")).unwrap(),
            old
        );
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn discovery_continuity_native_property_refuses_anchor_loss_before_permit_and_mutation() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let marker = f.markers().remove(0);
        let item = fs::read(f.project.join("tasks/Item.md")).unwrap();
        fs::remove_file(f.host.config_dir().join("routine-discovery-integrity-v1")).unwrap();
        assert!(
            f.execute_prepared(execution, |_| std::future::ready(Err(AppError::General(
                "must not authorize".into()
            ))))
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "admitted"
        );
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), item);
        drop(work);
        f.assert_fenced(&lifecycle);
        let diagnostic = f.owner.routine_discovery_diagnostics(&f.host).unwrap();
        assert!(!diagnostic.continuity_verified);
        assert_eq!(
            diagnostic.observed_intent_ids,
            Some(vec![marker.intent_id()])
        );

        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let item = fs::read(f.project.join("tasks/Item.md")).unwrap();
        assert!(
            f.execute_prepared(execution, |paths| {
                fs::remove_file(f.host.config_dir().join("routine-discovery-integrity-v1"))
                    .unwrap();
                std::future::ready(Ok(paths))
            })
            .await
            .is_err()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), item);
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "action_permitted"
        );
        assert!(f.owner.routine_discovery_inventory(&f.host).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn discovery_continuity_native_unmarked_property_does_not_infer_empty_namespace() {
        let f = Fixture::new().await;
        f.admit(fields(), CollectionEvent::ItemCreated).await;
        let before = fs::read(f.project.join("tasks/Item.md")).unwrap();
        fs::remove_file(f.host.config_dir().join("routine-discovery-integrity-v1")).unwrap();
        assert!(
            f.execute(|paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), before);
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&f.pool)
            .await
            .unwrap(),
            "admitted"
        );
    }

    // These are actual local bare Git repositories and independent clone
    // directories, each with its existing protected Collection/store owner.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    struct RemotePropertyFixture {
        _root: tempfile::TempDir,
        bare: PathBuf,
        cli: GitCli,
        first: Fixture,
        second: Fixture,
        first_access: RepositoryAccessState,
        second_access: RepositoryAccessState,
        first_snapshot: RepositoryAccessSnapshot,
        second_snapshot: RepositoryAccessSnapshot,
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    impl RemotePropertyFixture {
        async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let bare = root.path().join("remote.git");
            let cli = GitCli::detect().unwrap();
            Self::git(
                &cli,
                root.path(),
                &["init", "--bare", bare.to_str().unwrap()],
            )
            .await;
            let first = Fixture::new_with_remote(Some(&bare)).await;
            let second = Fixture::new_with_remote(Some(&bare)).await;
            let first_access = RepositoryAccessState::new();
            let second_access = RepositoryAccessState::new();
            let first_snapshot = first_access
                .verify_requested(
                    &cli,
                    &first.project,
                    &first.host.config_dir().join(ACCESS_STORE_FILE),
                    false,
                    |_| {},
                )
                .await
                .unwrap();
            let second_snapshot = second_access
                .verify_requested(
                    &cli,
                    &second.project,
                    &second.host.config_dir().join(ACCESS_STORE_FILE),
                    false,
                    |_| {},
                )
                .await
                .unwrap();
            Self {
                _root: root,
                bare,
                cli,
                first,
                second,
                first_access,
                second_access,
                first_snapshot,
                second_snapshot,
            }
        }

        async fn git(cli: &GitCli, path: &Path, args: &[&str]) -> String {
            let result = cli.exec(path, args).await.unwrap();
            assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
            result.stdout.trim().to_owned()
        }

        async fn claims(&self) -> String {
            Self::git(
                &self.cli,
                &self.bare,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/svode/routines/",
                ],
            )
            .await
        }

        #[cfg(unix)]
        fn hook(&self, body: &str) {
            svode_testkit::write_executable(
                self.bare.join("hooks/pre-receive"),
                format!("#!/bin/sh\nset -eu\nwhile read old new ref; do\n case \"$ref\" in refs/svode/routines/*)\n{body}\n;; esac\ndone\n"),
            ).unwrap();
        }

        async fn admit<'a>(
            &'a self,
            first: bool,
            lifecycle: &Lifecycle,
            work: &WorkLease,
            seed: &SeededAction,
            id: &str,
        ) -> Result<PreparedRemotePropertyAdmissionResult<'a>, PropertyActionError> {
            let (f, access, snapshot) = if first {
                (&self.first, &self.first_access, &self.first_snapshot)
            } else {
                (&self.second, &self.second_access, &self.second_snapshot)
            };
            admit_prepared_remote_property_action(
                &f.host,
                &f.owner,
                &f.claim,
                &f.runtime,
                lifecycle,
                work,
                &f.address,
                None,
                seed.run(id),
                access,
                &self.cli,
                snapshot,
                SeededAction::coordination(),
            )
            .await
        }

        #[cfg(unix)]
        async fn admitted<'a>(
            &'a self,
            lifecycle: &Lifecycle,
            work: &WorkLease,
            seed: &SeededAction,
        ) -> Box<AdmittedPreparedPropertyExecution<'a>> {
            let PreparedRemotePropertyAdmissionResult::Admitted(execution) = self
                .admit(true, lifecycle, work, seed, "run")
                .await
                .unwrap()
            else {
                panic!("actual remote property admission")
            };
            execution
        }

        async fn phase(f: &Fixture) -> String {
            sqlx::query_scalar("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&f.pool)
                .await
                .unwrap()
        }

        async fn queue(f: &Fixture) -> (String, Option<String>) {
            sqlx::query_as("SELECT state,json_extract(payload_json,'$.executionRunId') FROM routine_event_queue WHERE queue_key='queue'")
                .fetch_one(&f.pool).await.unwrap()
        }

        #[cfg(unix)]
        async fn assert_unresolved(f: &Fixture, lifecycle: &Lifecycle, phase: &str, old: &[u8]) {
            assert_eq!(Self::phase(f).await, phase);
            assert_eq!(Self::queue(f).await, ("pending".into(), None));
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                    .fetch_one(&f.pool)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                    .fetch_one(&f.pool)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            assert_eq!(f.markers().len(), 1);
            f.assert_fenced(lifecycle);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_actual_marker_intent_one_permit_page_and_terminal_clearance() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let trace = remote.bare.join("claim-trace");
        remote.hook(&format!(r#"
            test -f '{config}/routine-discovery-integrity-v1'
            set -- '{config}/.rt'/routine-discovery-v1-*
            test "$#" -eq 1
            test -f "$1"
            if [ -x /usr/bin/sqlite3 ]; then
                intent=$(/usr/bin/sqlite3 -readonly '{db}' "SELECT count(*) FROM routine_automatic_admissions WHERE phase='intent' AND intent_json IS NOT NULL AND attempt_json IS NOT NULL AND routine_run_id IS NULL")
                runs=$(/usr/bin/sqlite3 -readonly '{db}' 'SELECT count(*) FROM routine_runs')
            else
                intent=$(/usr/bin/python3 -c 'import sqlite3,sys; c=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True);print(c.execute("SELECT count(*) FROM routine_automatic_admissions WHERE phase=? AND intent_json IS NOT NULL AND attempt_json IS NOT NULL AND routine_run_id IS NULL",("intent",)).fetchone()[0])' '{db}')
                runs=$(/usr/bin/python3 -c 'import sqlite3,sys; c=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True);print(c.execute("SELECT count(*) FROM routine_runs").fetchone()[0])' '{db}')
            fi
            test "$intent" = 1
            test "$runs" = 0
            printf submitted >> '{trace}'
        "#, config=f.host.config_dir().display(), db=svode_core::routines::storage::database_path(&f.project).display(), trace=trace.display()));
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        assert_eq!(fs::read_to_string(&trace).unwrap(), "submitted");
        assert_eq!(RemotePropertyFixture::phase(f).await, "admitted");
        assert_eq!(
            RemotePropertyFixture::queue(f).await,
            ("active".into(), Some("run".into()))
        );
        assert_eq!(f.markers().len(), 1);
        f.assert_fenced(&lifecycle);
        assert!(execution.record().execution_scope.is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            0
        );
        let refs = remote.claims().await;
        assert_eq!(refs.lines().count(), 1);
        let authorizations = std::sync::atomic::AtomicUsize::new(0);
        let result = f
            .execute_prepared(execution, |paths| {
                let lifecycle = &lifecycle;
                let authorizations = &authorizations;
                async move {
                    assert_eq!(RemotePropertyFixture::phase(f).await, "action_permitted");
                    f.assert_fenced(lifecycle);
                    assert_eq!(f.markers().len(), 1);
                    assert!(paths.contains(&f.project.join("tasks/Item.md")));
                    assert!(paths.contains(&f.project.join("people/Person.md")));
                    authorizations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(paths)
                }
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        assert_eq!(authorizations.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(
            fs::read_to_string(f.project.join("tasks/Item.md"))
                .unwrap()
                .contains("reviewed: true")
        );
        assert!(
            fs::read_to_string(f.project.join("people/Person.md"))
                .unwrap()
                .contains("Item.md")
        );
        f.assert_history(result, None, "completed").await;
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
        assert!(
            f.execute(|_| std::future::ready(Err(AppError::General("must not replay".into()))))
                .await
                .is_err()
        );
        assert_eq!(remote.claims().await, refs);
        assert_eq!(fs::read_to_string(trace).unwrap(), "submitted");
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn remote_property_native_competing_real_clones_exact_loss_never_replays() {
        let remote = Box::pin(RemotePropertyFixture::new()).await;
        let a = &remote.first;
        let b = &remote.second;
        let sa = a.seed(fields(), CollectionEvent::ItemCreated).await;
        let sb = b.seed(fields(), CollectionEvent::ItemCreated).await;
        let la = a.lifecycle();
        let lb = b.lifecycle();
        let wa = a.work(&la);
        let wb = b.work(&lb);
        let (ra, rb) = tokio::join!(
            Box::pin(remote.admit(true, &la, &wa, &sa, "run")),
            Box::pin(remote.admit(false, &lb, &wb, &sb, "run"))
        );
        let (winner, win_lifecycle, loser, lose_lifecycle, lose_seed, lose_first, action) =
            match (ra.unwrap(), rb.unwrap()) {
                (
                    PreparedRemotePropertyAdmissionResult::Admitted(action),
                    PreparedRemotePropertyAdmissionResult::Refused {
                        result: PreparedRemoteRefusal::ResolvedLoss,
                        never_started_cleared: true,
                    },
                ) => (a, &la, b, &lb, &sb, false, action),
                (
                    PreparedRemotePropertyAdmissionResult::Refused {
                        result: PreparedRemoteRefusal::ResolvedLoss,
                        never_started_cleared: true,
                    },
                    PreparedRemotePropertyAdmissionResult::Admitted(action),
                ) => (b, &lb, a, &la, &sa, true, action),
                _ => panic!("exact actual winner and loss required"),
            };
        assert_eq!(RemotePropertyFixture::phase(loser).await, "lost");
        assert_eq!(
            RemotePropertyFixture::queue(loser).await,
            ("completed".into(), None)
        );
        assert!(read_run_by_id(&loser.pool, "run").await.unwrap().is_none());
        assert!(loser.markers().is_empty());
        assert!(!lose_lifecycle.has_pending_work());
        let old = fs::read(loser.project.join("tasks/Item.md")).unwrap();
        assert_eq!(
            Box::pin(winner.execute_prepared(action, |paths| std::future::ready(Ok(paths))))
                .await
                .unwrap(),
            RoutineRunTerminalStatus::Done
        );
        assert!(!win_lifecycle.has_pending_work());
        let refs = remote.claims().await;
        assert_eq!(refs.lines().count(), 1);
        let retry = loser.work(lose_lifecycle);
        assert!(matches!(
            Box::pin(remote.admit(lose_first, lose_lifecycle, &retry, lose_seed, "retry"))
                .await
                .unwrap(),
            PreparedRemotePropertyAdmissionResult::Refused {
                result: PreparedRemoteRefusal::Prepare(
                    svode_core::routines::automatic_admission::PrepareRemoteResult::Consumed
                ),
                never_started_cleared: false
            }
        ));
        assert_eq!(loser.markers().len(), 1);
        assert_eq!(fs::read(loser.project.join("tasks/Item.md")).unwrap(), old);
        assert_eq!(remote.claims().await, refs);
        drop(retry);
        loser.assert_fenced(lose_lifecycle);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_prepared_and_post_cas_sql_unknown_never_replay() {
        for (transition, phase, submitted) in
            [("intent", "prepared", false), ("admitted", "intent", true)]
        {
            let remote = RemotePropertyFixture::new().await;
            let f = &remote.first;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            sqlx::query(&format!("CREATE TRIGGER refuse_transition BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='{transition}' BEGIN SELECT RAISE(ABORT,'fixture lost response'); END"))
                .execute(&f.pool).await.unwrap();
            assert!(
                remote
                    .admit(true, &lifecycle, &work, &seed, "run")
                    .await
                    .is_err()
            );
            RemotePropertyFixture::assert_unresolved(f, &lifecycle, phase, &old).await;
            let refs = remote.claims().await;
            assert_eq!(!refs.is_empty(), submitted);
            let pending = svode_core::routines::automatic_admission::pending_remote_claims(&f.pool)
                .await
                .unwrap()
                .remove(0);
            assert_eq!(pending.may_have_submitted, submitted);
            if submitted {
                let observed = remote
                    .first_access
                    .observe_routine_claim(&remote.cli, &f.project, &pending.candidate)
                    .await
                    .unwrap();
                assert!(
                    matches!(observed, svode_core::git::access::RoutineClaimObservation::Proven(proof) if proof.won())
                );
            }
            sqlx::query("DROP TRIGGER refuse_transition")
                .execute(&f.pool)
                .await
                .unwrap();
            let retry = f.work(&lifecycle);
            assert!(matches!(
                remote
                    .admit(true, &lifecycle, &retry, &seed, "retry")
                    .await
                    .unwrap(),
                PreparedRemotePropertyAdmissionResult::Refused {
                    result: PreparedRemoteRefusal::Prepare(
                        svode_core::routines::automatic_admission::PrepareRemoteResult::Pending
                    ),
                    never_started_cleared: false
                }
            ));
            assert_eq!(remote.claims().await, refs);
            assert_eq!(f.markers().len(), 2);
            assert!(
                f.execute(|_| std::future::ready(Err(AppError::General(
                    "must not execute".into()
                ))))
                .await
                .is_err()
            );
            assert_eq!(RemotePropertyFixture::phase(f).await, phase);
            assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_unknown_rejection_and_actual_cas_retarget_retains() {
        for retarget in [false, true] {
            let remote = RemotePropertyFixture::new().await;
            let f = &remote.first;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            if retarget {
                let other = remote._root.path().join("other.git");
                RemotePropertyFixture::git(
                    &remote.cli,
                    remote._root.path(),
                    &["init", "--bare", other.to_str().unwrap()],
                )
                .await;
                remote.hook(&format!(
                    "git --git-dir='{}' config remote.origin.url '{}'",
                    f.project.join(".git").display(),
                    other.display()
                ));
            } else {
                remote.hook("exit 1");
            }
            let result = remote.admit(true, &lifecycle, &work, &seed, "run").await;
            assert!(
                result.is_err()
                    || matches!(
                        result.unwrap(),
                        PreparedRemotePropertyAdmissionResult::Refused {
                            result: PreparedRemoteRefusal::Unresolved(_),
                            never_started_cleared: false
                        }
                    )
            );
            RemotePropertyFixture::assert_unresolved(f, &lifecycle, "intent", &old).await;
            assert_eq!(!remote.claims().await.is_empty(), retarget);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_wrong_work_snapshot_stale_and_permit_unknown() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let wrong = lifecycle
            .admit(Work::Operation {
                operation: "page_update".into(),
                address: f.work_address(),
            })
            .unwrap();
        assert!(
            remote
                .admit(true, &lifecycle, &wrong, &seed, "wrong")
                .await
                .is_err()
        );
        drop(wrong);
        let work = f.work(&lifecycle);
        assert!(
            admit_prepared_remote_property_action(
                &f.host,
                &f.owner,
                &f.claim,
                &f.runtime,
                &lifecycle,
                &work,
                &f.address,
                None,
                seed.run("foreign"),
                &remote.first_access,
                &remote.cli,
                &remote.second_snapshot,
                SeededAction::coordination(),
            )
            .await
            .is_err()
        );
        drop(work);
        assert!(f.markers().is_empty());
        assert!(remote.claims().await.is_empty());
        sqlx::query("UPDATE routine_event_queue SET state='failed' WHERE queue_key='queue'")
            .execute(&f.pool)
            .await
            .unwrap();
        let stale = f.work(&lifecycle);
        assert!(matches!(
            remote
                .admit(true, &lifecycle, &stale, &seed, "stale")
                .await
                .unwrap(),
            PreparedRemotePropertyAdmissionResult::Refused {
                result: PreparedRemoteRefusal::Prepare(
                    svode_core::routines::automatic_admission::PrepareRemoteResult::Stale
                ),
                never_started_cleared: true
            }
        ));
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
        assert!(remote.claims().await.is_empty());
        sqlx::query("UPDATE routine_event_queue SET state='pending' WHERE queue_key='queue'")
            .execute(&f.pool)
            .await
            .unwrap();
        let work = f.work(&lifecycle);
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        sqlx::query("CREATE TRIGGER refuse_action BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='action_permitted' BEGIN SELECT RAISE(ABORT,'fixture lost action permission'); END").execute(&f.pool).await.unwrap();
        assert!(
            f.execute_prepared(
                execution,
                |_| -> std::future::Ready<Result<Vec<PathBuf>, AppError>> { panic!("no permit") }
            )
            .await
            .is_err()
        );
        assert_eq!(RemotePropertyFixture::phase(f).await, "admitted");
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert_eq!(f.markers().len(), 1);
        drop(work);
        f.assert_fenced(&lifecycle);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_changed_durable_winner_or_event_never_mutates() {
        for tamper in [
            "UPDATE routine_remote_claims SET claimed_by='changed'",
            "UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.origin','changed') WHERE queue_key='queue'",
        ] {
            let remote = RemotePropertyFixture::new().await;
            let f = &remote.first;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let execution = remote.admitted(&lifecycle, &work, &seed).await;
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            sqlx::query(tamper).execute(&f.pool).await.unwrap();
            assert!(
                f.execute_prepared(
                    execution,
                    |_| -> std::future::Ready<Result<Vec<PathBuf>, AppError>> {
                        panic!("different exact evidence")
                    }
                )
                .await
                .is_err()
            );
            assert_eq!(RemotePropertyFixture::phase(f).await, "admitted");
            assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            assert_eq!(f.markers().len(), 1);
            drop(work);
            f.assert_fenced(&lifecycle);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_retarget_after_permit_and_unknown_settlement_keep_fence() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let other = remote._root.path().join("other.git");
        RemotePropertyFixture::git(
            &remote.cli,
            remote._root.path(),
            &["init", "--bare", other.to_str().unwrap()],
        )
        .await;
        assert!(
            f.execute_prepared(execution, |paths| {
                let other = &other;
                let cli = &remote.cli;
                async move {
                    RemotePropertyFixture::git(
                        cli,
                        &f.project,
                        &["remote", "set-url", "origin", other.to_str().unwrap()],
                    )
                    .await;
                    Ok(paths)
                }
            })
            .await
            .is_err()
        );
        assert_eq!(RemotePropertyFixture::phase(f).await, "action_permitted");
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);

        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        sqlx::query("CREATE TRIGGER refuse_settlement BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'fixture unknown settlement'); END").execute(&f.pool).await.unwrap();
        assert!(
            f.execute_prepared(execution, |paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
        let item = fs::read_to_string(f.project.join("tasks/Item.md")).unwrap();
        assert!(item.contains("reviewed: true"));
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        assert_eq!(f.markers().len(), 1);
        assert!(
            f.execute(|_| std::future::ready(Err(AppError::General("must not replay".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.project.join("tasks/Item.md")).unwrap(),
            item
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn remote_property_native_exact_before_action_failure_and_refused_page_settle() {
        for missing in [false, true] {
            let remote = RemotePropertyFixture::new().await;
            let f = &remote.first;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let execution = remote.admitted(&lifecycle, &work, &seed).await;
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            if missing {
                fs::remove_file(f.project.join("tasks/Item.md")).unwrap();
            }
            let result = f
                .execute_prepared(execution, |_| {
                    assert!(!missing);
                    std::future::ready(Err(AppError::General(
                        "fixture denied exact Page plan".into(),
                    )))
                })
                .await
                .unwrap();
            assert_eq!(result, RoutineRunTerminalStatus::Failed);
            let reason = if missing {
                RoutineRunReasonCode::DispatchFailed
            } else {
                RoutineRunReasonCode::ActionError
            };
            f.assert_history(result, Some(reason), "failed").await;
            assert!(f.markers().is_empty());
            assert!(!lifecycle.has_pending_work());
            if !missing {
                assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            }
            assert_eq!(remote.claims().await.lines().count(), 1);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn different_property_boot(host: &RuntimeHost) -> LocalBootObservation {
        let machine = host.identity().machine.id;
        #[cfg(target_os = "macos")]
        return LocalBootObservation::from_macos_read(machine, uuid::Uuid::new_v4()).unwrap();
        #[cfg(target_os = "linux")]
        return LocalBootObservation::from_linux_read(machine, uuid::Uuid::new_v4()).unwrap();
    }

    #[cfg(any(unix, windows))]
    impl Fixture {
        #[cfg(unix)]
        async fn prepared_with_boot(
            &self,
            lifecycle: &Lifecycle,
            work: &WorkLease,
            seed: &SeededAction,
            read_boot: PropertyBootObserver<'_>,
        ) -> Result<PreparedPropertyResult<'static>, PropertyActionError> {
            admit_prepared_property_action(
                &self.host,
                &self.owner,
                &self.claim,
                &self.runtime,
                lifecycle,
                work,
                &self.address,
                None,
                seed.run("run"),
                SeededAction::coordination(),
                PreparedPropertyKind::Local {
                    repository_id: "fixture-repo".into(),
                    expires_at: seed.expires(),
                    current_repository: None,
                },
                None,
                read_boot,
            )
            .await
        }

        async fn execute_with_boot<F, Fut>(
            &self,
            execution: Box<AdmittedPreparedPropertyExecution<'_>>,
            authorize: F,
            read_boot: PropertyBootObserver<'_>,
        ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
        where
            F: Fn(Vec<PathBuf>) -> Fut,
            Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
        {
            execution
                .execute_with_boot::<GitCli, _, _>(
                    &self.host,
                    &self.owner,
                    &self.claim,
                    &self.runtime,
                    &self.address,
                    None,
                    &self.nonces,
                    None,
                    authorize,
                    read_boot,
                )
                .await
        }

        #[cfg(unix)]
        fn assert_witness(&self, witness: &PropertyOwnerBootWitness, intent: uuid::Uuid) {
            let [installation, ownership, project, space] = self
                .owner
                .physical_project_keys(&self.host, &self.claim, &self.project, &self.project)
                .unwrap();
            let physical =
                RoutinePhysicalBootBinding::new(installation, ownership, project, space).unwrap();
            assert!(witness.matches_intent(intent));
            assert!(witness.matches_current(
                self.writer(),
                self.host.identity().owner(),
                &physical,
                observe_local_boot_session(&self.host).unwrap(),
            ));
        }

        // Read the exact marker bytes independently while the admission
        // owns the namespace transaction and is waiting for SQLite.
        async fn await_durable_property_marker(&self) -> (uuid::Uuid, PropertyOwnerBootWitness) {
            let directory = self.host.config_dir().join(".rt");
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.join("p"))
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    for entry in fs::read_dir(&directory).unwrap() {
                        let entry = entry.unwrap();
                        if !entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("routine-discovery-v1-")
                        {
                            continue;
                        }
                        if let Ok(bytes) = fs::read(entry.path()) {
                            if let Ok(marker) = serde_json::from_slice::<Value>(&bytes) {
                                if let (Ok(intent), Ok(witness)) = (
                                    serde_json::from_value(marker["binding"]["intentId"].clone()),
                                    serde_json::from_value(
                                        marker["binding"]["propertyOwnerBootWitness"].clone(),
                                    ),
                                ) {
                                    match probe.try_lock() {
                                        Err(std::fs::TryLockError::WouldBlock) => {
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                40,
                                            ))
                                            .await;
                                            match probe.try_lock() {
                                                Err(std::fs::TryLockError::WouldBlock) => {
                                                    return (intent, witness);
                                                }
                                                Ok(()) => probe.unlock().unwrap(),
                                                Err(e) => panic!("lock probe: {e:?}"),
                                            }
                                        }
                                        Ok(()) => probe.unlock().unwrap(),
                                        Err(e) => panic!("lock probe: {e:?}"),
                                    }
                                }
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("durable witnessed marker before SQLite admission")
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_local_marker_before_claim_and_exact_readback() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let mut writer = f.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (result, (intent, witness)) = tokio::join!(
            f.prepared(&lifecycle, &work, &seed, "run", "fixture-repo"),
            async {
                let (intent, witness) = f.await_durable_property_marker().await;
                f.assert_witness(&witness, intent);
                f.assert_fenced(&lifecycle);
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                        .fetch_one(&mut *writer)
                        .await
                        .unwrap(),
                    0
                );
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                        .fetch_one(&mut *writer)
                        .await
                        .unwrap(),
                    0
                );
                writer.commit().await.unwrap();
                (intent, witness)
            }
        );
        let PreparedPropertyAdmissionResult::Admitted(execution) = result.unwrap() else {
            panic!("actual admission")
        };
        assert_eq!(
            execution
                .record()
                .admission
                .as_ref()
                .unwrap()
                .property_owner_boot_witness
                .as_deref(),
            Some(&witness)
        );
        assert!(
            execution
                .record()
                .admission
                .as_ref()
                .unwrap()
                .boot_witness
                .is_none()
        );
        assert!(execution.record().execution_scope.is_none());
        let markers = f.markers();
        assert_eq!(markers[0].intent_id(), intent);
        assert_eq!(markers[0].property_owner_boot_witness(), Some(&witness));
        let reopened = f
            .runtime
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let row = read_run_by_id(&reopened, "run").await.unwrap().unwrap();
        assert_eq!(
            row.admission
                .as_ref()
                .unwrap()
                .property_owner_boot_witness
                .as_deref(),
            Some(&witness)
        );
        assert!(
            read_admitted_property_action(&reopened, "run", f.writer())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(RemotePropertyFixture::phase(&f).await, "admitted");
        let result = f
            .execute_prepared(execution, |paths| {
                let f = &f;
                let witness = &witness;
                async move {
                    assert_eq!(RemotePropertyFixture::phase(f).await, "action_permitted");
                    assert_eq!(f.markers()[0].property_owner_boot_witness(), Some(witness));
                    let row = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
                    assert_eq!(
                        row.admission
                            .as_ref()
                            .unwrap()
                            .property_owner_boot_witness
                            .as_deref(),
                        Some(witness)
                    );
                    Ok(paths)
                }
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        assert!(!lifecycle.has_pending_work());
        assert!(f.markers().is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_remote_pending_witness_before_actual_cas() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let ready = remote.bare.join("intent-ready");
        let proceed = remote.bare.join("intent-proceed");
        // Actual receiving hook, bounded: hold the real CAS outside SQLite
        // while observing the already committed intent and marker together.
        remote.hook(&format!(
            r#"
            printf ready > '{ready}'
            i=0
            while [ ! -f '{proceed}' ]; do
                i=$((i+1))
                test "$i" -lt 1000
                sleep 0.01
            done
        "#,
            ready = ready.display(),
            proceed = proceed.display()
        ));
        let (result, witness) =
            tokio::join!(remote.admit(true, &lifecycle, &work, &seed, "run"), async {
                tokio::time::timeout(std::time::Duration::from_secs(8), async {
                    while !ready.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                let markers = f.markers();
                assert_eq!(markers.len(), 1);
                let marker = &markers[0];
                let witness = marker.property_owner_boot_witness().unwrap().clone();
                f.assert_witness(&witness, marker.intent_id());
                f.assert_fenced(&lifecycle);
                assert_eq!(RemotePropertyFixture::phase(f).await, "intent");
                let pending: AutomaticAdmission = serde_json::from_str(
                    &sqlx::query_scalar::<_, String>(
                        "SELECT intent_json FROM routine_automatic_admissions WHERE phase='intent'",
                    )
                    .fetch_one(&f.pool)
                    .await
                    .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    pending
                        .run()
                        .unwrap()
                        .admission
                        .property_owner_boot_witness
                        .as_deref(),
                    Some(&witness)
                );
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                        .fetch_one(&f.pool)
                        .await
                        .unwrap(),
                    0
                );
                fs::write(&proceed, b"continue").unwrap();
                witness
            });
        let PreparedRemotePropertyAdmissionResult::Admitted(execution) = result.unwrap() else {
            panic!("actual remote admission")
        };
        assert_eq!(
            execution
                .record()
                .admission
                .as_ref()
                .unwrap()
                .property_owner_boot_witness
                .as_deref(),
            Some(&witness)
        );
        assert!(execution.record().execution_scope.is_none());
        assert_eq!(f.markers()[0].property_owner_boot_witness(), Some(&witness));
        assert_eq!(RemotePropertyFixture::phase(f).await, "admitted");
        let result = f
            .execute_prepared(execution, |paths| {
                let f = &f;
                let witness = &witness;
                async move {
                    assert_eq!(RemotePropertyFixture::phase(f).await, "action_permitted");
                    assert_eq!(f.markers()[0].property_owner_boot_witness(), Some(witness));
                    Ok(paths)
                }
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        assert!(f.markers().is_empty());
        assert!(!lifecycle.has_pending_work());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_unavailable_or_changed_before_writer_never_claims() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        assert!(
            f.prepared_with_boot(&lifecycle, &work, &seed, &|| Err(
                BootSessionReadError::InvalidIdentity
            ))
            .await
            .is_err()
        );
        assert!(f.markers().is_empty());
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        drop(work);
        assert!(!lifecycle.has_pending_work());

        // An in-process reader cannot substitute a different kernel
        // generation at the independently validating marker owner.
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let wrong = different_property_boot(&f.host);
        assert!(
            f.prepared_with_boot(&lifecycle, &work, &seed, &|| Ok(wrong))
                .await
                .is_err()
        );
        assert!(f.markers().is_empty());
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        drop(work);
        f.assert_fenced(&lifecycle);

        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let mut writer = f.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let changed = std::sync::atomic::AtomicBool::new(false);
        let prior = observe_local_boot_session(&f.host).unwrap();
        let different = different_property_boot(&f.host);
        let read = || {
            Ok(if changed.load(std::sync::atomic::Ordering::SeqCst) {
                different
            } else {
                prior
            })
        };
        let (result, (_, witness)) = tokio::join!(
            f.prepared_with_boot(&lifecycle, &work, &seed, &read),
            async {
                let observed = f.await_durable_property_marker().await;
                f.assert_witness(&observed.1, observed.0);
                changed.store(true, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                        .fetch_one(&mut *writer)
                        .await
                        .unwrap(),
                    0
                );
                writer.commit().await.unwrap();
                observed
            }
        );
        assert!(result.is_err());
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(f.markers()[0].property_owner_boot_witness(), Some(&witness));
        drop(work);
        f.assert_fenced(&lifecycle);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_changed_or_missing_observation_before_and_after_permit() {
        for unavailable in [false, true] {
            let f = Fixture::new().await;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            let different = different_property_boot(&f.host);
            let read = || {
                if unavailable {
                    Err(BootSessionReadError::InvalidIdentity)
                } else {
                    Ok(different)
                }
            };
            assert!(
                f.execute_with_boot(
                    execution,
                    |_| -> std::future::Ready<Result<Vec<PathBuf>, AppError>> {
                        panic!("cannot authorize without original boot")
                    },
                    &read
                )
                .await
                .is_err()
            );
            assert_eq!(RemotePropertyFixture::phase(&f).await, "admitted");
            assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            assert_eq!(f.markers().len(), 1);
            drop(work);
            f.assert_fenced(&lifecycle);
        }

        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let lost = std::sync::atomic::AtomicBool::new(false);
        let prior = observe_local_boot_session(&f.host).unwrap();
        let read = || {
            if lost.load(std::sync::atomic::Ordering::SeqCst) {
                Err(BootSessionReadError::InvalidIdentity)
            } else {
                Ok(prior)
            }
        };
        assert!(
            f.execute_with_boot(
                execution,
                |paths| {
                    lost.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::future::ready(Ok(paths))
                },
                &read
            )
            .await
            .is_err()
        );
        assert_eq!(RemotePropertyFixture::phase(f).await, "action_permitted");
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
        assert!(
            read_run_by_id(&f.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(f.markers().len(), 1);
        drop(work);
        f.assert_fenced(&lifecycle);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_missing_or_changed_durable_witness_refuses_action() {
        for tamper in [
            "json_remove(admission_json,'$.propertyOwnerBootWitness')",
            "json_set(admission_json,'$.propertyOwnerBootWitness.boot.generation','00000000-0000-0000-0000-000000000001')",
        ] {
            let f = Fixture::new().await;
            let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
            let lifecycle = f.lifecycle();
            let work = f.work(&lifecycle);
            let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
            let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
            sqlx::query(&format!(
                "UPDATE routine_runs SET admission_json={tamper} WHERE routine_run_id='run'"
            ))
            .execute(&f.pool)
            .await
            .unwrap();
            assert!(
                f.execute_prepared(
                    execution,
                    |_| -> std::future::Ready<Result<Vec<PathBuf>, AppError>> {
                        panic!("changed durable row cannot authorize")
                    }
                )
                .await
                .is_err()
            );
            assert_eq!(RemotePropertyFixture::phase(&f).await, "admitted");
            assert_eq!(f.markers().len(), 1);
            assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), old);
            drop(work);
            f.assert_fenced(&lifecycle);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn property_owner_boot_native_remote_changed_pending_witness_keeps_own_fence() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let ready = remote.bare.join("intent-ready");
        let proceed = remote.bare.join("intent-proceed");
        remote.hook(&format!(
            r#"
            printf ready > '{ready}'
            i=0
            while [ ! -f '{proceed}' ]; do
                i=$((i+1))
                test "$i" -lt 1000
                sleep 0.01
            done
        "#,
            ready = ready.display(),
            proceed = proceed.display()
        ));
        let (result, ()) = tokio::join!(
            remote.admit(true, &lifecycle, &work, &seed, "run"),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(8), async {
                    while !ready.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(RemotePropertyFixture::phase(f).await, "intent");
                let markers = f.markers();
                f.assert_witness(
                    markers[0].property_owner_boot_witness().unwrap(),
                    markers[0].intent_id(),
                );
                // Change only the durable previous-owner boot identity;
                // the actual submitted receipt must not resolve this row.
                sqlx::query("UPDATE routine_automatic_admissions SET intent_json=json_set(intent_json,'$.admission.propertyOwnerBootWitness.boot.generation','00000000-0000-0000-0000-000000000001') WHERE phase='intent'")
                    .execute(&f.pool).await.unwrap();
                fs::write(&proceed, b"continue").unwrap();
            }
        );
        assert!(result.is_err());
        assert_eq!(RemotePropertyFixture::phase(f).await, "intent");
        assert_eq!(
            RemotePropertyFixture::queue(f).await,
            ("pending".into(), None)
        );
        assert!(read_run_by_id(&f.pool, "run").await.unwrap().is_none());
        assert_eq!(remote.claims().await.lines().count(), 1);
        assert_eq!(f.markers().len(), 1);
        drop(work);
        f.assert_fenced(&lifecycle);
    }

    #[cfg(windows)]
    mod windows_startup_property_recovery {
        include!("property_action/windows_startup_property_recovery_tests.rs");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    mod startup_property_recovery {
        include!("property_action/property_startup_recovery_tests.rs");
    }

    // A persisted post-verified released ACP fixture, not native positive
    // process cessation. The exact real marked Work remains retained while
    // the Routine definition changes to a property action.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn seed_released_agent_for_property(
        f: &Fixture,
        lifecycle: &Lifecycle,
        seed: &SeededAction,
    ) -> RoutineRunRecord {
        use crate::routine_execution::boot_witness::{
            PreparedLocalRoutineExecution, PreparedManualAdmissionResult,
        };
        use svode_core::{
            process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation},
            routines::boot_witness::RoutineBootScope,
        };
        let scope = RoutineBootScope {
            project_id: seed.admission.project_id.clone(),
            owner: seed.admission.owner.clone(),
            runtime: seed.admission.runtime,
            routine_id: "executing".into(),
            routine_run_id: "old-acp".into(),
            launch_id: "old-acp-launch".into(),
        };
        let definition = RoutineDefinition {
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            ..seed.definition.clone()
        };
        let admission = RoutineRunAdmission {
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: f.host.identity().owner(),
            },
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("fixture".into()),
            },
            ..seed.admission.clone()
        };
        let work = lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: "fixture".into(),
                    session: None,
                    cwd: f.project.clone(),
                },
                Some(f.address.clone()),
            )
            .unwrap();
        let PreparedManualAdmissionResult::Admitted(old) =
            PreparedLocalRoutineExecution::prepare(&f.host, &f.owner, &f.claim, scope.clone())
                .unwrap()
                .admit_manual(
                    &f.host,
                    &f.owner,
                    &f.claim,
                    &f.runtime,
                    lifecycle,
                    &work,
                    NewAdmittedRoutineRun {
                        routine_run_id: &scope.routine_run_id,
                        routine_id: &scope.routine_id,
                        definition_fingerprint: "previous-agent-definition",
                        definition: &definition,
                        admission: &admission,
                        operation_key: None,
                        launch_id: Some(&scope.launch_id),
                        accepted_at: seed.now,
                    },
                )
                .await
                .unwrap()
        else {
            panic!("actual old marked admission");
        };
        let id = old
            .record()
            .admission
            .as_ref()
            .unwrap()
            .execution_scope_id
            .unwrap();
        #[cfg(target_os = "macos")]
        let kind = ExecutionScopeKind::UnixBootOnly;
        #[cfg(target_os = "linux")]
        let kind: ExecutionScopeKind = {
            let unit = format!("svode-execution-{}.scope", id.simple());
            serde_json::from_value(serde_json::json!({
                "kind": "linux_systemd",
                "unit": unit,
                "invocation": uuid::Uuid::new_v4().simple().to_string(),
                "controlGroup": format!("/user.scope/{unit}"),
            }))
            .unwrap()
        };
        let observation = ExecutionScopeObservation { id, kind };
        assert!(observation.valid());
        let time = (seed.now + chrono::Duration::seconds(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        sqlx::query("UPDATE routine_runs SET execution_scope_json=?,terminal_status='done',terminal_reason='original receipt',terminal_observed_at=?,updated_at=?,session_status=NULL,scope_cessation_at=? WHERE routine_run_id='old-acp'")
            .bind(serde_json::to_string(&observation).unwrap())
            .bind(&time).bind(&time).bind(&time).execute(&f.pool).await.unwrap();
        drop((work, old));
        read_run_by_id(&f.pool, "old-acp").await.unwrap().unwrap()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn clearance_pending_native_local_property_refuses_after_agent_definition_change() {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let old = seed_released_agent_for_property(&f, &lifecycle, &seed).await;
        let before = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let work = f.work(&lifecycle);
        let PreparedPropertyAdmissionResult::ClearancePending {
            record,
            never_started_cleared: true,
        } = f
            .prepared(&lifecycle, &work, &seed, "next-property", "fixture-repo")
            .await
            .unwrap()
        else {
            panic!("local property cannot bypass retained ACP");
        };
        assert_eq!(*record, old);
        assert_eq!(
            RemotePropertyFixture::queue(&f).await,
            ("pending".into(), None)
        );
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), before);
        assert_eq!(f.markers().len(), 1);
        assert_eq!(f.markers()[0].routine_run_id(), "old-acp");
        assert!(
            read_run_by_id(&f.pool, "next-property")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_admissions")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            0
        );
        drop(work);
        assert_eq!(lifecycle.status().work.len(), 1);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn clearance_pending_native_remote_property_refuses_after_agent_definition_change() {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let old = seed_released_agent_for_property(f, &lifecycle, &seed).await;
        let before = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let work = f.work(&lifecycle);
        let PreparedRemotePropertyAdmissionResult::Refused {
            result: PreparedRemoteRefusal::ClearancePending(record),
            never_started_cleared: true,
        } = remote
            .admit(true, &lifecycle, &work, &seed, "next-property")
            .await
            .unwrap()
        else {
            panic!("remote property cannot bypass retained ACP");
        };
        assert_eq!(*record, old);
        assert_eq!(
            RemotePropertyFixture::queue(f).await,
            ("pending".into(), None)
        );
        assert!(remote.claims().await.is_empty());
        assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), before);
        assert_eq!(f.markers().len(), 1);
        assert!(
            read_run_by_id(&f.pool, "next-property")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_admissions")
                .fetch_one(&f.pool)
                .await
                .unwrap(),
            0
        );
        drop(work);
        assert_eq!(lifecycle.status().work.len(), 1);
    }
}
