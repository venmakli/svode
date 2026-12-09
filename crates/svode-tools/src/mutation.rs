//! Mutation policy of the public MCP surface.
//!
//! MCP mutations are agent-origin and never autocommit: the library calls
//! the shared core operations without a commit sink, and Git history stays
//! an explicit user action. Before the first source write every repository
//! of the planned touched-set is authorized through the host access state.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use svode_core::git::access::{
    RepositoryAccessBlocker, RepositoryAccessRefusal, local_repository_root,
    scope_authorized_mutation_paths, scope_authorized_paths,
};
use svode_core::git::cli::GitCli;
use svode_core::git::state::detected_cli;
use svode_core::page::PageError;
use svode_core::page::naming::DocumentNameConflict;
use svode_core::page::write::PageRuntime;

use crate::error::ToolError;
use crate::host::{MutationRuntime, ToolHost};
use crate::result::{ContentBlock, ToolCallResult};

/// Failure of a shared mutation: core errors keep their evidence until the
/// public projection, host failures are already business errors.
pub(crate) enum MutationError {
    Page(PageError),
    Business(ToolError),
    /// Every repository of the touched-set that refused the write; the
    /// public error is the refusal of the first of them.
    AccessDenied {
        first: ToolError,
        blockers: Vec<RepositoryAccessBlocker>,
    },
}

impl RepositoryAccessRefusal for MutationError {
    fn access_blockers(&self) -> Option<&[RepositoryAccessBlocker]> {
        match self {
            Self::AccessDenied { blockers, .. } => Some(blockers),
            _ => None,
        }
    }
}

impl From<PageError> for MutationError {
    fn from(error: PageError) -> Self {
        Self::Page(error)
    }
}

impl From<ToolError> for MutationError {
    fn from(error: ToolError) -> Self {
        Self::Business(error)
    }
}

impl From<MutationError> for ToolError {
    fn from(error: MutationError) -> Self {
        match error {
            MutationError::Page(error) => error.into(),
            MutationError::Business(error) => error,
            MutationError::AccessDenied { first, .. } => first,
        }
    }
}

/// Public projection of a failed mutation. A name conflict keeps its
/// container and conflicting Page evidence.
pub(crate) fn failure(error: MutationError) -> Result<ToolCallResult, ToolError> {
    match error {
        MutationError::Page(PageError::DocumentNameConflict(conflict)) => {
            Ok(page_name_conflict_result(conflict))
        }
        error => Err(error.into()),
    }
}

fn page_name_conflict_result(conflict: DocumentNameConflict) -> ToolCallResult {
    let message = "Page name is already used in this container";
    ToolCallResult {
        content: vec![ContentBlock::text(message)],
        structured_content: Some(json!({
            "error": {
                "code": "PAGE_NAME_CONFLICT",
                "message": message,
                "parentPath": conflict.parent_path,
                "conflicts": conflict.conflicts,
            }
        })),
        is_error: true,
    }
}

/// Authorizes the planned touched-set of a mutation in `space`: every
/// distinct local repository once, all before the first write.
pub(crate) async fn authorize(
    host: &impl ToolHost,
    space: &str,
    mut paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, MutationError> {
    // Standalone CLI/MCP has no accepted version context and keeps its
    // established source/permission behavior.
    if svode_core::git::version_context::VersionWork::current().is_none() {
        paths.push(PathBuf::from(space));
        return authorize_checked(host, paths).await;
    }
    // The Space itself is a permission/checking boundary, not an
    // additional touched path when the operation supplied exact sources.
    let actual = if paths.is_empty() {
        vec![PathBuf::from(space)]
    } else {
        paths.clone()
    };
    svode_core::git::version_context::admit_mutation_paths(&actual)
        .await
        .map_err(ToolError::from)?;
    paths.push(PathBuf::from(space));
    authorize_checked(host, paths).await?;
    Ok(actual)
}

/// Authorizes exactly the planned touched-set, without adding its Space,
/// then lets the host prepare what the mutation publishes into. Every
/// repository is checked before the refusal, which names all refusing
/// repositories; any other failure stops the check.
pub(crate) async fn authorize_paths(
    host: &impl ToolHost,
    paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, MutationError> {
    svode_core::git::version_context::admit_mutation_paths(&paths)
        .await
        .map_err(ToolError::from)?;
    authorize_checked(host, paths).await
}

async fn authorize_checked(
    host: &impl ToolHost,
    paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, MutationError> {
    let mut repositories = HashSet::new();
    let mut first = None;
    let mut blockers = Vec::new();
    for path in &paths {
        let repository = local_repository_root(path).map_err(ToolError::from)?;
        if !repositories.insert(repository.clone()) {
            continue;
        }
        if let Err(error) = svode_core::git::version_context::VersionWork::unscoped(
            host.require_mutation_access(&repository),
        )
        .await
        {
            let Some(blocker) = access_blocker(&error, &repository) else {
                return Err(error.into());
            };
            blockers.push(blocker);
            first.get_or_insert(error);
        }
    }
    if let Some(first) = first {
        return Err(MutationError::AccessDenied { first, blockers });
    }
    host.prepare_mutation(&paths).await?;
    Ok(paths)
}

fn access_blocker(error: &ToolError, repository: &Path) -> Option<RepositoryAccessBlocker> {
    if error.code != "REPOSITORY_ACCESS_DENIED" {
        return None;
    }
    let evidence = |key: &str| {
        error
            .evidence
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    Some(RepositoryAccessBlocker {
        repository_id: evidence("repositoryId")?,
        repository_path: svode_core::system_path::user_facing_path(repository),
        status: evidence("status")?,
        reason: evidence("reason")?,
    })
}

/// Runs the source phase of a mutation under the write guard of its
/// touched-set; later writes are re-checked against the repositories
/// authorized before it started.
pub(crate) async fn within_authorized<T>(
    host: &impl ToolHost,
    paths: Vec<PathBuf>,
    operation: impl Future<Output = Result<T, ToolError>>,
) -> Result<T, ToolError> {
    scope_authorized_mutation_paths(
        paths,
        async {
            host.mutation_runtime()
                .updates
                .recheck_current_short_sources()
                .await?;
            operation.await
        },
        ToolError::from,
    )
    .await
}

/// `SOURCE_BUSY` of the write guard names the first touched source of the
/// held repository; a source inside `space` is named relative to it, like
/// every other path of the public result.
pub(crate) fn space_relative_busy(space: &str, mut error: ToolError) -> ToolError {
    if error.code == "SOURCE_BUSY"
        && let Some(Value::String(path)) = error.evidence.get_mut("path")
        && let Ok(relative) = Path::new(path.as_str()).strip_prefix(space)
    {
        *path = relative.to_string_lossy().replace('\\', "/");
    }
    error
}

/// Runs a Routine launch with the repositories authorized for it. A launch
/// is not a source write and holds no write guard.
pub(crate) async fn within_authorized_launch<T>(
    paths: Vec<PathBuf>,
    operation: impl Future<Output = Result<T, ToolError>>,
) -> Result<T, ToolError> {
    scope_authorized_paths(paths, operation, ToolError::from).await
}

/// Host mutation runtime with the detected Git CLI as date provider.
pub(crate) struct PageHandles<'a> {
    pub(crate) runtime: MutationRuntime<'a>,
    git_dates: Option<GitCli>,
}

impl<'a> PageHandles<'a> {
    pub(crate) fn of(host: &'a impl ToolHost) -> Self {
        Self {
            runtime: host.mutation_runtime(),
            git_dates: detected_cli(),
        }
    }

    pub(crate) fn page(&self) -> PageRuntime<'_, GitCli> {
        PageRuntime {
            index: self.runtime.index,
            updates: self.runtime.updates,
            nonces: self.runtime.nonces,
            git_dates: self.git_dates.as_ref(),
        }
    }

    pub(crate) fn git_dates(&self) -> Option<&GitCli> {
        self.git_dates.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_core::page::naming::DocumentNameConflictEvidence;

    #[test]
    fn an_access_blocker_names_its_repository_by_the_user_facing_path() {
        let denied = ToolError::from(svode_core::git::GitError::RepositoryAccessDenied {
            repository_id: "repo-opaque".to_string(),
            status: "read_only".to_string(),
            reason: "none".to_string(),
        });

        let blocker = access_blocker(&denied, Path::new(r"\\?\C:\work\compliance")).unwrap();

        assert_eq!(blocker.repository_path, r"C:\work\compliance");
        assert_eq!(blocker.repository_id, "repo-opaque");
        assert_eq!(
            (blocker.status.as_str(), blocker.reason.as_str()),
            ("read_only", "none")
        );
        assert!(
            access_blocker(
                &ToolError::new("GIT_NOT_FOUND", "Git not found"),
                Path::new("/work/compliance")
            )
            .is_none()
        );
    }

    #[test]
    fn name_conflict_result_preserves_container_and_conflicting_page_evidence() {
        let result = failure(MutationError::Page(PageError::DocumentNameConflict(
            DocumentNameConflict {
                parent_path: Some("docs".to_string()),
                conflicts: vec![DocumentNameConflictEvidence {
                    path: "docs/existing.md".to_string(),
                    title: "Existing".to_string(),
                }],
            },
        )))
        .unwrap();

        assert!(result.is_error);
        let error = &result.structured_content.unwrap()["error"];
        assert_eq!(error["code"], "PAGE_NAME_CONFLICT");
        assert_eq!(error["parentPath"], "docs");
        assert_eq!(error["conflicts"][0]["path"], "docs/existing.md");
        assert_eq!(error["conflicts"][0]["title"], "Existing");
    }
}
