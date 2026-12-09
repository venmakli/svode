//! Shared definition operations; only execution-capable placements project launches.
use crate::error::AppError;
use crate::routines::RoutineOperations;
use std::path::{Path, PathBuf};
use svode_core::git::{access::RepositoryAccessState, state::GitRuntime};
use svode_core::index::state::IndexRuntimeState;
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineCatalogSnapshot, RoutineDefinition, RoutineLiveEvidence,
    RoutineMutationResult, RoutineOwnerInputKind,
};
use svode_core::routines::service::{
    self, ManagedRoutineMutationResult, RoutineMutationContext, RoutineMutationHost,
    RoutineMutationIntent, RoutineMutationOrigin, RoutineMutationPolicyContext,
    RoutineNamingIntent, RoutineRepositoryTarget, RoutineValidationIntent,
};
use svode_core::routines::store_state::RoutineStoreState;

pub trait RoutineDefinitionHost: Sync {
    fn routine_git(&self) -> &GitRuntime;
    fn routine_access(&self) -> &RepositoryAccessState;
    fn routine_access_store(&self) -> Result<PathBuf, AppError>;
    fn routine_index(&self) -> &IndexRuntimeState;
    fn routine_stores(&self) -> &RoutineStoreState;
    fn routine_live_evidence(&self) -> RoutineLiveEvidence;
    fn defines_only(&self) -> bool;
    fn emit_routine_invalidation(&self, owner: &ResolvedRoutineOwner);
}

pub(crate) struct RoutineMutationRuntime<'a> {
    git: &'a GitRuntime,
    access: &'a RepositoryAccessState,
    store: &'a Path,
    defines_only: bool,
}
impl<'a> RoutineMutationRuntime<'a> {
    pub(crate) fn new(
        git: &'a GitRuntime,
        access: &'a RepositoryAccessState,
        store: &'a Path,
        defines_only: bool,
    ) -> Self {
        Self {
            git,
            access,
            store,
            defines_only,
        }
    }
}
impl RoutineRepositoryTarget for RoutineMutationRuntime<'_> {
    type Error = AppError;
    async fn mutation_repository(&self, owner: &ResolvedRoutineOwner) -> Result<PathBuf, AppError> {
        mutation_repository(self.git, owner).await
    }
}
impl RoutineMutationHost for RoutineMutationRuntime<'_> {
    fn defines_only(&self) -> bool {
        self.defines_only
    }
    async fn authorize_mutation(&self, repository: &Path) -> Result<(), AppError> {
        authorize_mutation(self.git, self.access, self.store, repository).await
    }
}

#[derive(Debug)]
pub struct RoutineOwnerInput {
    pub project_path: String,
    pub space_path: String,
    pub space_id: String,
    pub owner_path: String,
    pub owner_kind: RoutineOwnerInputKind,
}

impl RoutineOwnerInput {
    pub fn resolve(self) -> Result<ResolvedRoutineOwner, AppError> {
        Ok(service::resolve_owner(
            Path::new(&self.project_path),
            Path::new(&self.space_path),
            &self.space_id,
            &self.owner_path,
            self.owner_kind,
        )?)
    }
}

impl<T: RoutineDefinitionHost + Sync> RoutineOperations for T {
    async fn routines_list(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineCatalogSnapshot, AppError> {
        let routine_stores = self.routine_stores();
        let index_state = self.routine_index();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let live_evidence = self.routine_live_evidence();
        if self.defines_only() {
            return Ok(service::discover_owner(&owner).await?);
        }
        Ok(service::read_catalog(routine_stores, index_state, &live_evidence, &owner).await?)
    }

    async fn routines_refresh(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineCatalogSnapshot, AppError> {
        self.routines_list(project_path, space_path, space_id, owner_path, owner_kind)
            .await
    }

    async fn routines_create(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        definition: RoutineDefinition,
    ) -> Result<RoutineMutationResult, AppError> {
        let git_state = self.routine_git();
        let access_state = self.routine_access();
        let routine_stores = self.routine_stores();
        let index_state = self.routine_index();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let definition = match service::normalize_create_candidate(definition) {
            Ok(definition) => definition,
            Err(message) => return Ok(RoutineMutationResult::Blocked { message }),
        };
        let access_store_path = self.routine_access_store()?;
        let live_evidence = self.routine_live_evidence();
        let host = RoutineMutationRuntime::new(
            git_state,
            access_state,
            &access_store_path,
            self.defines_only(),
        );
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores,
            index_state,
            live_evidence: &live_evidence,
            short_source: None,
        };
        let result = service::create_managed(
            owner.clone(),
            definition,
            RoutineMutationIntent {
                validation: RoutineValidationIntent::CompleteDefinition,
                naming: RoutineNamingIntent::MaterializeCanonicalFilename,
            },
            user_policy_context(),
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(self, &owner, &result);
        Ok(mutation_result(result))
    }

    async fn routines_update(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: String,
        materialize_filename: bool,
        definition: RoutineDefinition,
    ) -> Result<RoutineMutationResult, AppError> {
        let git_state = self.routine_git();
        let access_state = self.routine_access();
        let routine_stores = self.routine_stores();
        let index_state = self.routine_index();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let access_store_path = self.routine_access_store()?;
        let live_evidence = self.routine_live_evidence();
        let host = RoutineMutationRuntime::new(
            git_state,
            access_state,
            &access_store_path,
            self.defines_only(),
        );
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores,
            index_state,
            live_evidence: &live_evidence,
            short_source: None,
        };
        let result = service::update_managed(
            owner.clone(),
            routine_id,
            expected_fingerprint,
            definition,
            RoutineMutationIntent {
                validation: RoutineValidationIntent::IntermediateEdit,
                naming: if materialize_filename {
                    RoutineNamingIntent::MaterializeCanonicalFilename
                } else {
                    RoutineNamingIntent::PreserveCurrentFilename
                },
            },
            user_policy_context(),
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(self, &owner, &result);
        Ok(mutation_result(result))
    }

    async fn routines_delete(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Result<RoutineMutationResult, AppError> {
        let git_state = self.routine_git();
        let access_state = self.routine_access();
        let routine_stores = self.routine_stores();
        let index_state = self.routine_index();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let access_store_path = self.routine_access_store()?;
        let live_evidence = self.routine_live_evidence();
        let host = RoutineMutationRuntime::new(
            git_state,
            access_state,
            &access_store_path,
            self.defines_only(),
        );
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores,
            index_state,
            live_evidence: &live_evidence,
            short_source: None,
        };
        let result = service::delete_managed(
            owner.clone(),
            routine_id,
            expected_fingerprint,
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(self, &owner, &result);
        Ok(mutation_result(result))
    }
}

fn user_policy_context() -> RoutineMutationPolicyContext {
    RoutineMutationPolicyContext {
        origin: RoutineMutationOrigin::User,
        automatic_execution_acknowledged: true,
    }
}

fn emit_applied_invalidation(
    host: &impl RoutineDefinitionHost,
    owner: &ResolvedRoutineOwner,
    result: &ManagedRoutineMutationResult,
) {
    if matches!(result, ManagedRoutineMutationResult::Applied { .. }) {
        host.emit_routine_invalidation(owner);
    }
}

fn mutation_result(result: ManagedRoutineMutationResult) -> RoutineMutationResult {
    match result {
        ManagedRoutineMutationResult::Applied {
            routine_id,
            snapshot,
            changed_paths,
            warnings,
        } => RoutineMutationResult::Applied {
            routine_id,
            snapshot,
            changed_paths,
            warnings,
        },
        ManagedRoutineMutationResult::Conflict {
            current_fingerprint,
        } => RoutineMutationResult::Stale {
            current_fingerprint,
        },
        ManagedRoutineMutationResult::NameConflict { conflict } => {
            RoutineMutationResult::NameConflict { conflict }
        }
        ManagedRoutineMutationResult::Blocked { message, .. } => {
            RoutineMutationResult::Blocked { message }
        }
    }
}

pub async fn mutation_repository(
    git: &GitRuntime,
    owner: &ResolvedRoutineOwner,
) -> Result<PathBuf, AppError> {
    let cli = git.require_cli()?;
    Ok(
        svode_core::git::ops::resolve_target_repo(&cli, &owner.project_path, &owner.space_path)
            .await?
            .1,
    )
}

pub async fn authorize_mutation(
    git: &GitRuntime,
    access: &RepositoryAccessState,
    store: &Path,
    repository: &Path,
) -> Result<(), AppError> {
    authorize_mutation_snapshot(git, access, store, repository)
        .await
        .map(|_| ())
}

/// Same local authorization and error mapping used by ordinary Routine
/// mutations, retaining the actual repository access generation for guard
/// readback. No remote capability probe or mutation is introduced.
pub(crate) async fn authorize_mutation_snapshot(
    git: &GitRuntime,
    access: &RepositoryAccessState,
    store: &Path,
    repository: &Path,
) -> Result<svode_core::git::access::RepositoryAccessSnapshot, AppError> {
    svode_core::git::access::ensure_mutation_paths_were_authorized(&[repository.to_path_buf()])?;
    let cli = git.require_cli()?;
    access
        .require_mutation(&cli, repository, store)
        .await
        .map_err(|error| crate::git::access::mutation_error(error, repository))
}
