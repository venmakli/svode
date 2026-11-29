use std::path::PathBuf;

use svode_core::git::access::RepositoryAccessSnapshot;

use crate::error::AppError;

/// Checks every repository of the touched-set against its local snapshot
/// before any side effect and refuses once with all blocking repositories,
/// in the order the plan names them. Any other failure stops the check.
pub async fn require_each_repository<F, Fut>(
    paths: impl IntoIterator<Item = PathBuf>,
    mut require: F,
) -> Result<Vec<RepositoryAccessSnapshot>, AppError>
where
    F: FnMut(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<RepositoryAccessSnapshot, AppError>>,
{
    let mut authorized = Vec::new();
    let mut blockers = Vec::new();
    let mut repositories = std::collections::HashSet::new();
    for path in paths {
        let repository = svode_core::git::access::local_repository_root(&path)?;
        if !repositories.insert(repository.clone()) {
            continue;
        }
        match require(repository).await {
            Ok(snapshot) => authorized.push(snapshot),
            Err(AppError::RepositoryAccessDenied {
                blockers: denied, ..
            }) if !denied.is_empty() => blockers.extend(denied),
            Err(error) => return Err(error),
        }
    }
    let Some(first) = blockers.first().cloned() else {
        return Ok(authorized);
    };
    Err(AppError::RepositoryAccessDenied {
        repository_id: first.repository_id,
        status: first.status,
        reason: first.reason,
        blockers,
    })
}
