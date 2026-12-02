use crate::actors::{ActorCandidate, ActorCatalogState};
use crate::error::AppError;
use std::path::Path;
use svode_core::git::cli::GitCli;
pub async fn actors(
    actor_catalog: &ActorCatalogState,
    git_cli: &GitCli,
    space: &Path,
    _all_time: bool,
) -> Result<Vec<ActorCandidate>, AppError> {
    Ok(actor_catalog.snapshot(git_cli, space).await?.candidates())
}

pub async fn refresh_actors(
    actor_catalog: &ActorCatalogState,
    git_cli: &GitCli,
    space: &Path,
    _all_time: bool,
) -> Result<Vec<ActorCandidate>, AppError> {
    Ok(actor_catalog.refresh(git_cli, space).await?.candidates())
}
