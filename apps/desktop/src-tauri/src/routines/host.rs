//! Desktop host adapter for the shared Routine definition owner: Git target
//! selection and repository authorization of the current runtime.

use std::path::{Path, PathBuf};

use svode_core::routines::model::ResolvedRoutineOwner;
use svode_core::routines::service::RoutineRepositoryTarget;

use crate::AppError;
use crate::git::GitState;
use crate::git::access::RepositoryAccessState;

/// Git target selection of a Routine owner.
pub(crate) struct RoutineGitTarget<'a> {
    git_state: &'a GitState,
}

impl<'a> RoutineGitTarget<'a> {
    pub(crate) fn new(git_state: &'a GitState) -> Self {
        Self { git_state }
    }
}

impl RoutineRepositoryTarget for RoutineGitTarget<'_> {
    type Error = AppError;

    async fn mutation_repository(&self, owner: &ResolvedRoutineOwner) -> Result<PathBuf, AppError> {
        mutation_repository(self.git_state, owner).await
    }
}

/// The Git repository a Routine owner commits into.
pub(crate) async fn mutation_repository(
    git_state: &GitState,
    owner: &ResolvedRoutineOwner,
) -> Result<PathBuf, AppError> {
    svode_runtime::routines::host::mutation_repository(git_state.runtime().as_ref(), owner).await
}

pub(crate) async fn authorize_mutation(
    git_state: &GitState,
    access_state: &RepositoryAccessState,
    access_store_path: &Path,
    repository: &Path,
) -> Result<(), AppError> {
    svode_runtime::routines::host::authorize_mutation(
        git_state.runtime().as_ref(),
        access_state.core(),
        access_store_path,
        repository,
    )
    .await
}
