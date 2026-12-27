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
            permit_admitted_property_action, settle_permitted_property_action,
            verify_permitted_property_action,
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
    identity::RuntimeHost,
    local::{LocalOwner, ProjectLease},
    project_runtime::ProjectRuntime,
};
use svode_protocol::ProjectAddress;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::{
    git::service::GitService,
    lifecycle::{Lifecycle, PropertyRoutineIntent, RoutineWorkProtection, Work, WorkLease},
    project_runtime::CurrentPropertySelection,
    routine_execution::attempt::PreparedRemoteRefusal,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::routines::{
    automatic_admission::AutomaticAdmitResult,
    model::{RoutineExecutionAgent, RoutineOwnerKind, RoutineRunInitiator},
    operational::validate_admission,
    store_state::RoutineStoreState,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_protocol::RequestAddress;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::git::{
    GitError,
    access::{
        ACCESS_STORE_FILE, PreparedRoutineRepository, RepositoryAccessStatus, RoutineClaimAttempt,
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
    Git(#[from] GitError),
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
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct RetainedProperty<'a> {
    protection: RoutineWorkProtection,
    intent: PropertyRoutineIntent,
    space: PropertySpace,
    collection_key: String,
    store: Arc<RoutineStoreState>,
    repository: PropertyRepositoryBinding<'a>,
    current: CurrentPropertyHold<'a>,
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
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) enum PreparedPropertyRefusal {
    Local(AutomaticAdmitResult),
    Remote(PreparedRemoteRefusal),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) enum PreparedPropertyResult<'a> {
    Admitted(Box<AdmittedPreparedPropertyExecution<'a>>),
    Refused { result: PreparedPropertyRefusal },
}

/// The original Work and the one-use action granted to this attempt.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct AdmittedPreparedPropertyExecution<'a> {
    action: Box<AdmittedPropertyAction>,
    retained: RetainedProperty<'a>,
}
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct CurrentPropertyHold<'a> {
    selection: CurrentPropertySelection<'a>,
    // Dropping the original WorkLease would retain but make the existing
    // property protection non-actionable. The original handoff owns it.
    _work: WorkLease,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl AdmittedPreparedPropertyExecution<'_> {
    pub fn record(&self) -> &svode_core::routines::model::RoutineRunRecord {
        self.action.record()
    }

    pub fn definition(&self) -> &svode_core::routines::model::RoutineDefinition {
        self.action.definition()
    }

    pub fn event(&self) -> &svode_core::routines::observation::CollectionEventPayload {
        self.action.event()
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
        let current = &self.retained.current;
        let source = AcceptingSource {
            host,
            owner,
            runtime,
            lease: current.selection.claim(),
            address: current.selection.project(),
            space_id: current.selection.space_id(),
            retained: Some(&self.retained),
        };
        source.verify_current_property_action(&self.action).await?;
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

        let current = &self.retained.current;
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
        };
        let cli = git.runtime().cli()?;
        // This is automatic local-owner work, not the most recently
        // connected client (nor an ambient remotely authenticated request).
        // The shared Git owner captures the existing local author at begin.
        let execute = async {
            let space = source.verify_current_property_action(&self.action).await?;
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
                git,
            ))
            .await
        };
        let status = VersionWork::unscoped(scope_project(project, Box::pin(execute))).await?;
        Ok((status, invalidation))
    }
}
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
    let lease = selection.claim();
    let project = selection.project();
    let space_id = selection.space_id();
    validate_admission(&run)?;
    let source = AcceptingSource {
        host,
        owner,
        lease,
        runtime,
        address: project,
        space_id,
        retained: None,
    };
    let space = source.observe_space()?;
    let admission = run.admission;
    if admission.project_id != project.project_id
        || admission.owner.space_id != space.space_id
        || admission.runtime != source.execution_owner()
        || admission.executor != RoutineExecutionAgent::Runtime
        || admission.owner.kind != RoutineOwnerKind::Collection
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
        lifecycle.matches_provisional_property_work(&work, project, &expected_work)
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
    let selected_is_current = || selection.matches_current_before_action();
    if !selected_is_current() {
        return Err(PropertyActionError::Unavailable);
    }
    let access = selection.access_owner();
    let snapshot = selection.access_snapshot();
    let repository = match snapshot.status {
        RepositoryAccessStatus::Local => {
            PreparedRoutineRepository::observe_local(
                access,
                cli,
                &space.space,
                &host.config_dir().join(ACCESS_STORE_FILE),
                snapshot,
            )
            .await?
        }
        RepositoryAccessStatus::Writable => {
            PreparedRoutineRepository::prepare_fresh_remote_claim(
                access,
                cli,
                &space.project,
                &space.space,
                &host.config_dir().join(ACCESS_STORE_FILE),
                snapshot,
                Some((selection.repository(), selection.intent().repository_id())),
                &original_source_is_current,
            )
            .await?
        }
        _ => None,
    }
    .map(Box::new)
    .ok_or(PropertyActionError::Unavailable)?;
    if !repository.repository_path().starts_with(&space.project)
        || !space.space.starts_with(repository.repository_path())
    {
        return Err(PropertyActionError::Unavailable);
    }
    use svode_core::routines::automatic_admission::CurrentAutomaticResult;
    let unavailable = || PropertyActionError::Unavailable;
    if repository.repository_id() != selection.intent().repository_id()
        || repository.repository_path() != selection.repository()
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
            &work,
            project,
            &expected_work,
            lease,
            &space.project,
            &intent,
        )
        .ok_or_else(unavailable)?;
    let store = runtime
        .routines()
        .hold_verified_store(&space.key, &space.space)
        .await?;
    if store.incarnation() != selection.database() {
        return Err(unavailable());
    }
    let result = Box::pin(store.admit_current_automatic(
        selection.intent(),
        &repository,
        snapshot.status == RepositoryAccessStatus::Writable,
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
    let refused = |result| PreparedPropertyResult::Refused { result };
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
    Ok(PreparedPropertyResult::Admitted(Box::new(
        AdmittedPreparedPropertyExecution {
            action: Box::new(action),
            retained: RetainedProperty {
                protection,
                intent,
                space,
                collection_key,
                store: runtime.routines().clone(),
                repository,
                current: CurrentPropertyHold {
                    selection,
                    _work: work,
                },
            },
        },
    )))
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
    fn current_retained(&self) -> bool {
        self.retained.is_some_and(|retained| {
            retained
                .protection
                .matches_property(self.lease, &retained.intent)
                && retained.intent.admission.project_id == self.address.project_id
                && retained.intent.admission.runtime == self.execution_owner()
                && Arc::ptr_eq(&retained.store, self.runtime.routines())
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

    fn current_selection_before_action(&self) -> bool {
        self.retained
            .is_some_and(|r| r.current.selection.matches_current_before_action())
    }
    async fn verify_retained(&self) -> Result<(), PropertyActionError> {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(retained) = self.retained {
            if !self.current_retained() {
                return Err(PropertyActionError::Unavailable);
            }
            if !retained.repository.verify_current().await? || !self.current_retained() {
                return Err(PropertyActionError::Unavailable);
            }
            if self
                .runtime
                .routines()
                .observe_verified_incarnation(&retained.space.key, &retained.space.space)
                .await?
                != retained.current.selection.database()
            {
                return Err(PropertyActionError::Unavailable);
            }
            if !self.current_retained() {
                return Err(PropertyActionError::Unavailable);
            }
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
        action: Box<AdmittedPropertyAction>,
        detail: &str,
    ) -> Result<RoutineRunTerminalStatus, PropertyActionError> {
        let pool = self.checked_pool(space).await?;
        require_settlement(
            fail_admitted_property_action(
                &pool,
                *action,
                self.execution_owner(),
                Utc::now(),
                detail,
            )
            .await?,
        )?;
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

async fn execute_property_action_on<E, F, Fut>(
    source: AcceptingSource<'_>,
    space: PropertySpace,
    action: Box<AdmittedPropertyAction>,
    nonces: &WriteNonceRegistry,
    git_dates: Option<&E>,
    authorize: F,
    git: &GitService,
) -> Result<RoutineRunTerminalStatus, PropertyActionError>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let live = match source.live_entry(&space, &action).await {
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
        .live_entry(&space, &action)
        .await
        .map_err(|_| PropertyActionError::Unavailable)?
        != live
    {
        return Err(PropertyActionError::Unavailable);
    }
    let permit = permit_admitted_property_action(&pool, *action, source.execution_owner())
        .await?
        .ok_or(PropertyActionError::Unavailable)?;
    // Only our successful one-use permit allows entry into the Page owner;
    // a committed-but-lost response cannot be reconstructed by a retry.
    source
        .verify_before_mutation(&space, &live, &permit)
        .await?;
    let current = source.retained.ok_or(PropertyActionError::Unavailable)?;
    // The exact action gate has committed. Only now prepare/begin its
    // own ordinary Routine group; stale pre-permit handoffs cannot
    // close unrelated versions just by requesting execution.
    let (key, work) = match git
        .routine_began(current.repository.repository().repository_path())
        .await
    {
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
        execute_permitted_property(source, space, live, permit, nonces, git_dates, authorize).await
    });
    let result = crate::identity::scope_version_work(work, action).await;
    // The synchronous Page effect future has returned. The same Git
    // Keep the physical claim until the asynchronous Git group closes.
    git.end_turn_later_holding(key, Some(claim));
    result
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
                    .map(|r| &r.current)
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
