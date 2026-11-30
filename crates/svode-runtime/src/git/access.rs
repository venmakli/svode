use std::path::{Path, PathBuf};

use svode_core::git::GitError;
use svode_core::git::access::{
    RepositoryAccessBlocker, RepositoryAccessSnapshot, RepositoryAccessState,
};
use svode_core::git::cli::GitCli;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability RepositoryAccess;
    trait RepositoryAccessOperations {
        RepositoryAccessGet => repository_access_get(space_path: String)
          -> RepositoryAccessSnapshot, AppError; Space, Read; |p| Address::SpaceConfig { space: &p.space_path, project: None };
          @channel ["spacePath" => space_path];
        RepositoryAccessVerify => repository_access_verify(space_path: String)
          -> RepositoryAccessSnapshot, AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space_path, project: None };
          @channel ["spacePath" => space_path];
        RepositoryAccessActivate => repository_access_activate(space_path: String)
          -> RepositoryAccessSnapshot, AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space_path, project: None };
          @channel ["spacePath" => space_path];
    }
}

impl svode_core::git::access::RepositoryAccessObserver
    for crate::subscriptions::SignalSubscriptions
{
    fn publication_changed(&self, repository_id: &str) {
        self.publish(&crate::signals::Signal::Git(
            super::GitSignal::RepositoryAccessChanged {
                repository_id: repository_id.to_owned(),
            },
        ));
    }
}

/// Emit checking and completion from the same lifecycle on both placements.
pub async fn verify_requested(
    access: &RepositoryAccessState,
    cli: &GitCli,
    space: &Path,
    store: &Path,
    automatic: bool,
    changed: impl Fn(&str),
) -> Result<RepositoryAccessSnapshot, AppError> {
    let result = access
        .verify_requested(cli, space, store, automatic, &changed)
        .await;
    match &result {
        Ok(snapshot) => changed(&snapshot.repository_id),
        Err(_) => {
            if let Ok(snapshot) = access.snapshot(cli, space, store).await {
                changed(&snapshot.repository_id);
            }
        }
    }
    Ok(result?)
}

pub fn mutation_error(error: GitError, path: &Path) -> AppError {
    match error {
        GitError::RepositoryAccessDenied {
            repository_id,
            status,
            reason,
        } => {
            let root = svode_core::git::access::local_repository_root(path)
                .unwrap_or_else(|_| path.to_owned());
            AppError::RepositoryAccessDenied {
                blockers: vec![RepositoryAccessBlocker {
                    repository_id: repository_id.clone(),
                    repository_path: svode_core::system_path::user_facing_path(&root),
                    status: status.clone(),
                    reason: reason.clone(),
                }],
                repository_id,
                status,
                reason,
            }
        }
        error => error.into(),
    }
}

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
