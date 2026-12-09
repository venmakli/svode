//! Managed attachment import: stage the source next to its owner, convert a
//! leaf Page into a folder when the owner has to exist, publish the copy under
//! a portable name, and materialize the repository routing rule for it.
//!
//! The operation owns validation, the planned touched-set, the canonical
//! content handoff, the staged cleanup and the rollback of a failed import.
//! The host supplies the shared runtime handles, the Git LFS readiness
//! evidence and the delivery of the resulting invalidation.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::Serialize;

use crate::collections::engine::relation_move_mutation_paths_with_project;
use crate::git::access::ensure_mutation_paths_were_authorized;
use crate::git::cli::GitCli;
use crate::git::path::{RootMode, normalize_repo_relative, repo_relative_from_base};
use crate::git::pending::{StructuralChange, StructuralOp};
use crate::git::state::GitRepositoryState;
use crate::index::backlinks;
use crate::index::state::IndexRuntimeState;
use crate::index::update::IndexUpdateState;
use crate::page::filename;
use crate::page::identity::{
    ContentOwnerKind, SemanticIdentity, SourceShape, resolve_markdown_identity_for_path,
};
use crate::page::store;
use crate::page::write::SourceSnapshot;
use crate::page::{PageError, disk_spelling, ensure_path_in_space};
use crate::storage::config::AssetsSpaceConfig;
use crate::storage::connection::LfsNotReady;
use crate::storage::managed_route::apply_managed_import_route_with_source;
use crate::storage::policy::{self, ManagedBinaryRoute};
use crate::storage::scope::resolve_assets_scope_for_key;
use crate::structure::ops::{HeldCommits, republish_after_rollback};
use crate::structure::{self, StructuralCommitSink, StructureRuntime};

use super::format::{classify_binary_path, mime_for};

/// Which surface requested the mutation. Desktop records structural history,
/// MCP explicitly commits nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOrigin {
    Desktop,
    Mcp,
}

/// Git LFS readiness evidence of a route on this device. Every host answers
/// it with the core import check of its Git runtime
/// (`storage::connection::check_import_readiness`), which never reaches the
/// Git LFS server; the operation asks instead of checking itself, so fixtures
/// can stand in for the device tools and store. A route that is not ready
/// answers its reason.
pub trait LfsReadiness: Sync {
    fn lfs_ready<'a>(
        &'a self,
        repo_dir: &'a Path,
        config: &'a AssetsSpaceConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), LfsNotReady>> + Send + 'a>>;
}

/// Shared runtime a managed import publishes into.
pub struct ImportRuntime<'a> {
    pub index: &'a IndexRuntimeState,
    pub updates: &'a IndexUpdateState<'a>,
    pub repository: &'a GitRepositoryState,
    pub cli: Option<&'a GitCli>,
    pub commits: Option<&'a dyn StructuralCommitSink>,
    pub lfs: Option<&'a dyn LfsReadiness>,
}

impl Clone for ImportRuntime<'_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for ImportRuntime<'_> {}

impl<'a> ImportRuntime<'a> {
    fn structure(&self) -> StructureRuntime<'a, GitCli> {
        StructureRuntime {
            index: self.index,
            updates: self.updates,
            git_dates: self.cli,
            commits: self.commits,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedImportSourceInfo {
    pub name: String,
    pub size_bytes: u64,
    pub mime: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedImportResult {
    /// The content the import addressed, in the disk spelling, before a
    /// leaf conversion.
    #[serde(skip)]
    pub source_path: String,
    pub content_path: String,
    pub attachment_path: String,
    pub markdown_url: String,
    pub cover_path: String,
    pub file_name: String,
    pub mime: String,
    pub size_bytes: u64,
    pub changed_paths: Vec<String>,
    #[serde(skip)]
    pub delivery: ManagedImportDelivery,
}

/// What the host has to invalidate after a successful import.
#[derive(Debug, Clone)]
pub struct ManagedImportDelivery {
    pub project_path: PathBuf,
    pub space_path: PathBuf,
    pub owner_paths: Vec<String>,
    pub attachment_path: String,
    pub canonical_content_path: String,
    pub converted_page: bool,
}

#[derive(Debug, Clone)]
pub struct ManagedImportPlan {
    project_path: PathBuf,
    repository_path: PathBuf,
    space_path: PathBuf,
    space_id: Option<String>,
    content_path: String,
    canonical_content_path: String,
    owner_path: String,
    parent_owner_path: String,
    source_path: PathBuf,
    requested_file_name: String,
    requires_conversion: bool,
    storage_config: AssetsSpaceConfig,
    binary_route: ManagedBinaryRoute,
    affected_paths: Vec<PathBuf>,
}

impl ManagedImportPlan {
    pub fn affected_paths(&self) -> &[PathBuf] {
        &self.affected_paths
    }

    pub fn requires_conversion(&self) -> bool {
        self.requires_conversion
    }
}

pub fn inspect_import_source(source_path: &str) -> Result<ManagedImportSourceInfo, PageError> {
    let source = validate_regular_source(Path::new(source_path))?;
    let metadata = fs::metadata(&source)?;
    let name = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| PageError::PathNotAccessible(source.display().to_string()))?
        .to_string();
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    Ok(ManagedImportSourceInfo {
        name,
        size_bytes: metadata.len(),
        mime: mime_for(&extension).to_string(),
    })
}

/// The canonical owner of the requested import before any source bytes arrive.
/// Reused by the plan, so a transfer cannot develop another destination policy.
#[derive(Debug)]
pub struct ManagedImportDestination {
    pub project_path: PathBuf,
    pub space_path: PathBuf,
    pub content_path: String,
    key: crate::index::IndexKey,
    canonical_content_path: String,
    owner_path: String,
    parent_owner_path: String,
    requires_conversion: bool,
}

pub async fn resolve_managed_import_destination(
    index: &IndexRuntimeState,
    project_path: &Path,
    space_id: Option<&str>,
    content_path: &str,
) -> Result<ManagedImportDestination, PageError> {
    let project_path = fs::canonicalize(project_path)?;
    let key = index
        .key_for_project_space_id(&project_path, space_id)
        .await?;
    let space_path = fs::canonicalize(index.dir_for_key(&key).await?)?;
    let registered = crate::page::resolve_space_target(&project_path, space_id)?;
    if registered.space_path != space_path || !space_path.starts_with(&project_path) {
        return Err(PageError::PathNotAccessible(format!(
            "Space escapes Project boundary: {}",
            space_path.display()
        )));
    }

    let content_path = normalize_repo_relative(content_path, RootMode::Reject)?;
    ensure_path_in_space(&space_path, &content_path)?;
    let content_path = disk_spelling(&space_path, &content_path);
    ensure_no_symlink_components(&space_path, Path::new(&content_path))?;
    let content_abs = space_path.join(&content_path);
    let content_metadata = fs::symlink_metadata(&content_abs).map_err(|error| {
        PageError::PathNotAccessible(format!(
            "contentPath must be existing Markdown content: {error}"
        ))
    })?;
    if content_metadata.file_type().is_symlink() || !content_metadata.is_file() {
        return Err(PageError::PathNotAccessible(
            "contentPath must reference a regular Markdown Page, Collection item, or owner README"
                .to_string(),
        ));
    }
    if content_abs
        .extension()
        .and_then(|value| value.to_str())
        .is_none_or(|value| !value.eq_ignore_ascii_case("md"))
    {
        return Err(PageError::PathNotAccessible(
            "contentPath must reference Markdown content".to_string(),
        ));
    }
    let canonical_content_abs = fs::canonicalize(&content_abs)?;
    if !canonical_content_abs.starts_with(&space_path) {
        return Err(PageError::PathNotAccessible(format!(
            "contentPath escapes selected Space: {content_path}"
        )));
    }

    let identity = semantic_identity_for_path(&space_path, &content_path)?;
    if !eligible_import_identity(identity) {
        return Err(PageError::PathNotAccessible(
            "contentPath must belong to a Page, Collection item, Space README, or Collection README"
                .to_string(),
        ));
    }
    let requires_conversion = identity.is_page() && identity.source_shape == SourceShape::File;
    let (canonical_content_path, owner_path) = if requires_conversion {
        let nested = nested_content_path(&content_path)?;
        let owner = Path::new(&nested)
            .parent()
            .map(normalize_relative_display)
            .unwrap_or_else(|| ".".to_string());
        (nested, owner)
    } else {
        let owner = Path::new(&content_path)
            .parent()
            .map(normalize_relative_display)
            .unwrap_or_else(|| ".".to_string());
        (content_path.clone(), owner)
    };
    let parent_owner_path = Path::new(&content_path)
        .parent()
        .map(normalize_relative_display)
        .unwrap_or_else(|| ".".to_string());

    if requires_conversion {
        let prospective_owner = space_path.join(&owner_path);
        if store::name_taken_portably(&prospective_owner, None)? {
            return Err(PageError::FileAlreadyExists(owner_path.clone()));
        }
    } else {
        ensure_no_symlink_components(&space_path, Path::new(&owner_path))?;
    }

    Ok(ManagedImportDestination {
        project_path,
        space_path,
        content_path,
        key,
        canonical_content_path,
        owner_path,
        parent_owner_path,
        requires_conversion,
    })
}

pub async fn plan_managed_import(
    index: &IndexRuntimeState,
    project_path: &Path,
    space_id: Option<&str>,
    content_path: &str,
    source_path: &Path,
    file_name: Option<&str>,
) -> Result<ManagedImportPlan, PageError> {
    plan_managed_import_with_updates(
        index,
        project_path,
        space_id,
        content_path,
        source_path,
        file_name,
        None,
    )
    .await
}

pub async fn plan_managed_import_with_updates(
    index: &IndexRuntimeState,
    project_path: &Path,
    space_id: Option<&str>,
    content_path: &str,
    source_path: &Path,
    file_name: Option<&str>,
    updates: Option<&crate::index::update::IndexUpdateState<'_>>,
) -> Result<ManagedImportPlan, PageError> {
    let ManagedImportDestination {
        project_path,
        space_path,
        content_path,
        key,
        canonical_content_path,
        owner_path,
        parent_owner_path,
        requires_conversion,
    } = resolve_managed_import_destination(index, project_path, space_id, content_path).await?;
    let source_path = validate_regular_source(source_path)?;
    let source_size = fs::metadata(&source_path)?.len();
    let requested_file_name = validate_import_file_name(file_name.unwrap_or_else(|| {
        source_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("file")
    }))?;
    let scope = resolve_assets_scope_for_key(index, &project_path, key).await?;
    let binary_route =
        policy::evaluate_managed_binary_route(&scope.config, &requested_file_name, source_size)?;
    let mut affected_paths = if requires_conversion {
        structure::plan::backlink_mutation_paths_with_updates(
            index,
            &space_path.to_string_lossy(),
            Some(&project_path.to_string_lossy()),
            &content_path,
            false,
            updates,
        )
        .await?
    } else {
        vec![space_path.join(&owner_path)]
    };
    if requires_conversion {
        affected_paths.extend(relation_move_mutation_paths_with_project(
            &space_path.to_string_lossy(),
            Some(&project_path.to_string_lossy()),
            &content_path,
            &canonical_content_path,
        )?);
        affected_paths.push(space_path.join(&content_path));
        affected_paths.push(space_path.join(&canonical_content_path));
        affected_paths.push(space_path.join(".svode/order.json"));
    }
    affected_paths.push(scope.repo_dir.clone());
    match binary_route {
        ManagedBinaryRoute::LocalExtension | ManagedBinaryRoute::LocalThreshold => {
            affected_paths.push(scope.repo_dir.join(".gitignore"));
        }
        ManagedBinaryRoute::LfsThreshold => {
            affected_paths.push(scope.repo_dir.join(".gitattributes"));
        }
        ManagedBinaryRoute::LfsExtension | ManagedBinaryRoute::DirectGit => {}
    }
    affected_paths.sort();
    affected_paths.dedup();

    Ok(ManagedImportPlan {
        project_path,
        repository_path: scope.repo_dir,
        space_path,
        space_id: space_id.map(ToString::to_string),
        content_path,
        canonical_content_path,
        owner_path,
        parent_owner_path,
        source_path,
        requested_file_name,
        requires_conversion,
        storage_config: scope.config,
        binary_route,
        affected_paths,
    })
}

pub async fn execute_managed_import(
    runtime: ImportRuntime<'_>,
    origin: MutationOrigin,
    plan: ManagedImportPlan,
) -> Result<ManagedImportResult, PageError> {
    execute_managed_import_cancellable(runtime, origin, plan, &|| false, &|| Ok(())).await
}

/// The accepted operation remains alive until this transaction finishes.
/// Cancellation before the publication point rolls back even a converted leaf;
/// cancellation after publication does not abandon routing or index repair.
pub async fn execute_managed_import_cancellable(
    runtime: ImportRuntime<'_>,
    origin: MutationOrigin,
    plan: ManagedImportPlan,
    cancelled: &(dyn Fn() -> bool + Sync),
    confirm_owner: &(dyn Fn() -> Result<(), PageError> + Sync),
) -> Result<ManagedImportResult, PageError> {
    check_import_cancelled(cancelled)?;
    debug_assert!(origin != MutationOrigin::Mcp || runtime.commits.is_none());
    let revalidated = plan_managed_import_with_updates(
        runtime.index,
        &plan.project_path,
        plan.space_id.as_deref(),
        &plan.content_path,
        &plan.source_path,
        Some(&plan.requested_file_name),
        Some(runtime.updates),
    )
    .await?;
    if plan.space_path != revalidated.space_path
        || plan.content_path != revalidated.content_path
        || plan.canonical_content_path != revalidated.canonical_content_path
    {
        return Err(PageError::SourceStale {
            path: plan.content_path,
        });
    }
    ensure_mutation_paths_were_authorized(revalidated.affected_paths())?;
    check_import_cancelled(cancelled)?;

    if matches!(
        revalidated.binary_route,
        ManagedBinaryRoute::LfsExtension | ManagedBinaryRoute::LfsThreshold
    ) {
        let ready = match runtime.lfs {
            Some(probe) => {
                probe
                    .lfs_ready(&revalidated.repository_path, &revalidated.storage_config)
                    .await
            }
            None => Err(LfsNotReady::LfsToolingUnavailable {
                detail: "this host cannot check the Git LFS route".to_string(),
            }),
        };
        ready.map_err(PageError::LfsNotReady)?;
    }

    check_import_cancelled(cancelled)?;
    let before = fingerprint_candidates(revalidated.affected_paths());
    let temp_parent = if revalidated.requires_conversion {
        revalidated
            .space_path
            .join(&revalidated.content_path)
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| PageError::PathNotAccessible(revalidated.content_path.clone()))?
    } else {
        revalidated.space_path.join(&revalidated.owner_path)
    };
    runtime.updates.recheck_current_short_sources().await?;
    let staged_source = revalidated.source_path.clone();
    // Capture the exact staging parent before queuing the existing blocking
    // copy. A replaced parent is not an authorized staging destination.
    let parent_identity = same_file::Handle::from_path(&temp_parent)?;
    let temp_path = tokio::task::spawn_blocking(move || {
        staged_copy(&staged_source, &temp_parent, parent_identity)
    })
    .await
    .map_err(|error| PageError::Storage(format!("managed import copy task failed: {error}")))??;

    if let Err(error) = runtime.updates.recheck_current_short_sources().await {
        return Err(PageError::Recovery {
            cause: error.to_string(),
            paths: vec![temp_path.path.display().to_string()],
        });
    }
    check_import_cancelled(cancelled)?;
    confirm_owner()?;
    // Every step from the first write on runs under one snapshot of the
    // authorized plan; a leaf Page relocates into its folder.
    let space = revalidated.space_path.to_string_lossy().into_owned();
    let project = revalidated.project_path.to_string_lossy().into_owned();
    let owner_abs = revalidated.space_path.join(&revalidated.owner_path);
    let sources = revalidated
        .affected_paths
        .iter()
        .filter(|path| !path.is_dir())
        .cloned()
        .collect::<Vec<_>>();
    let mut snapshot = SourceSnapshot::capture(
        &sources,
        revalidated.requires_conversion.then(|| {
            (
                revalidated.space_path.join(&revalidated.content_path),
                revalidated
                    .space_path
                    .join(&revalidated.canonical_content_path),
            )
        }),
    )?;
    // Nothing apart from the staged copy has been mutated yet. A replacement
    // discovered after the snapshot is not ours to roll back.
    check_import_cancelled(cancelled)?;
    confirm_owner()?;
    runtime.updates.recheck_current_short_sources().await?;
    let held = runtime.commits.map(HeldCommits::new);
    let steps = StructureRuntime {
        commits: held.as_ref().map(|held| held as &dyn StructuralCommitSink),
        ..runtime.structure()
    };
    let mutation = async {
        check_import_cancelled(cancelled)?;
        if revalidated.requires_conversion {
            if let Err(error) = structure::convert_to_folder(
                &space,
                &revalidated.content_path,
                Some(&project),
                steps,
            )
            .await
            {
                // A directory that already has the name is not this import's.
                if !matches!(error, PageError::FileAlreadyExists(_)) {
                    snapshot.track_created_dir(owner_abs.clone());
                }
                // The snapshot holds the leaf, its README and the folder, so
                // its rollback reports only what stays changed.
                return Err(match error {
                    PageError::Recovery { cause, .. } => PageError::General(cause),
                    error => error,
                });
            }
            snapshot.track_created_dir(owner_abs.clone());
            #[cfg(test)]
            crate::page::write::checkpoint("import_convert")?;
        }

        // Re-prove the exact canonical destination immediately before the
        // publication link. The core owns the legitimate leaf relocation;
        // an unrelated alias/replacement is not another destination.
        if revalidated.requires_conversion {
            let converted = resolve_managed_import_destination(
                runtime.index,
                &revalidated.project_path,
                revalidated.space_id.as_deref(),
                &revalidated.canonical_content_path,
            )
            .await?;
            if converted.space_path != revalidated.space_path
                || converted.content_path != revalidated.canonical_content_path
                || converted.owner_path != revalidated.owner_path
                || converted.requires_conversion
            {
                return Err(PageError::SourceStale {
                    path: revalidated.canonical_content_path.clone(),
                });
            }
        } else {
            confirm_owner()?;
        }
        check_import_cancelled(cancelled)?;
        runtime.updates.recheck_current_short_sources().await?;
        let (attachment_abs, file_name) =
            publish_staged_copy(&temp_path, &owner_abs, &revalidated.requested_file_name)?;
        snapshot.track_created(attachment_abs.clone());
        #[cfg(test)]
        crate::page::write::checkpoint("import_publish")?;
        let repository_attachment_path = repo_relative_from_base(
            &revalidated.repository_path,
            &attachment_abs,
            RootMode::Reject,
        )?;
        let local_extensions = policy::supported_binary_routing(&revalidated.storage_config)
            .map(|routing| policy::effective_local_extensions(&routing))?;
        let policy_paths = apply_managed_import_route_with_source(
            runtime.repository,
            runtime.cli,
            &revalidated.repository_path,
            revalidated.binary_route,
            &repository_attachment_path,
            &local_extensions,
            Some(runtime.updates),
        )
        .await?;
        runtime.updates.recheck_current_short_sources().await?;
        #[cfg(test)]
        crate::page::write::checkpoint("import_route")?;
        let metadata = fs::metadata(&attachment_abs)?;
        let attachment_path =
            repo_relative_from_base(&revalidated.space_path, &attachment_abs, RootMode::Reject)?;
        let markdown_url = backlinks::make_relative_link_between(
            &revalidated
                .space_path
                .join(&revalidated.canonical_content_path),
            &attachment_abs,
        );
        let cover_path = backlinks::make_relative_path(&revalidated.space_path, &attachment_abs);
        let extension = attachment_abs
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if let Some(commits) = steps.commits {
            let mut commit_paths = policy_paths.clone();
            if !matches!(
                revalidated.binary_route,
                ManagedBinaryRoute::LocalExtension | ManagedBinaryRoute::LocalThreshold
            ) {
                commit_paths.push(attachment_abs.clone());
            }
            if !commit_paths.is_empty() {
                commits.schedule(
                    &revalidated.project_path,
                    &revalidated.repository_path,
                    StructuralChange::new(StructuralOp::Create(file_name.clone())),
                    commit_paths,
                );
            }
        }

        let mut candidates = revalidated.affected_paths.clone();
        candidates.push(attachment_abs.clone());
        candidates.extend(policy_paths);
        let changed_paths = changed_project_paths(&before, &candidates, &revalidated.project_path);
        let mut owner_paths = BTreeSet::from([revalidated.owner_path.clone()]);
        if revalidated.requires_conversion {
            owner_paths.insert(revalidated.parent_owner_path.clone());
        }

        Ok(ManagedImportResult {
            source_path: revalidated.content_path.clone(),
            content_path: revalidated.canonical_content_path.clone(),
            attachment_path: attachment_path.clone(),
            markdown_url,
            cover_path,
            file_name,
            mime: mime_for(&extension).to_string(),
            size_bytes: metadata.len(),
            changed_paths,
            delivery: ManagedImportDelivery {
                project_path: revalidated.project_path.clone(),
                space_path: revalidated.space_path.clone(),
                owner_paths: owner_paths.into_iter().collect(),
                attachment_path,
                canonical_content_path: revalidated.canonical_content_path.clone(),
                converted_page: revalidated.requires_conversion,
            },
        })
    }
    .await;

    match mutation {
        Ok(result) => {
            if let Some(held) = held {
                held.release();
            }
            Ok(result)
        }
        Err(error) => {
            let wrote = snapshot.relocated();
            let error = snapshot.rollback_current(error, runtime.updates).await;
            if wrote {
                republish_after_rollback(runtime.structure(), Some(&project), &space, &sources)
                    .await;
            }
            Err(error)
        }
    }
}

fn eligible_import_identity(identity: SemanticIdentity) -> bool {
    identity.is_page()
        || matches!(
            identity.owner_kind,
            Some(ContentOwnerKind::Space | ContentOwnerKind::Collection)
        )
}

fn semantic_identity_for_path(space: &Path, path: &str) -> Result<SemanticIdentity, PageError> {
    Ok(resolve_markdown_identity_for_path(
        space,
        path,
        crate::index::knowledge::is_agent_context_source(path),
    )?)
}

fn nested_content_path(path: &str) -> Result<String, PageError> {
    let path = normalize_repo_relative(path, RootMode::Reject)?;
    let stem = Path::new(&path)
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| PageError::PathNotAccessible(path.clone()))?;
    let parent = Path::new(&path).parent().unwrap_or(Path::new(""));
    Ok(if parent.as_os_str().is_empty() {
        format!("{stem}/README.md")
    } else {
        format!("{}/{stem}/README.md", normalize_relative_display(parent))
    })
}

fn validate_regular_source(path: &Path) -> Result<PathBuf, PageError> {
    if !path.is_absolute() {
        return Err(PageError::PathNotAccessible(
            "sourcePath must be an absolute path to a readable local regular file".to_string(),
        ));
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        PageError::PathNotAccessible(format!(
            "sourcePath could not be inspected ({}): {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(PageError::PathNotAccessible(
            "sourcePath must point to a regular file, not a directory or symbolic link".to_string(),
        ));
    }
    fs::canonicalize(path).map_err(PageError::Io)
}

pub fn validate_import_file_name(value: &str) -> Result<String, PageError> {
    let candidate = value.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    if candidate.is_empty() || matches!(candidate, "." | "..") {
        return Err(PageError::PathNotAccessible(
            "attachment file name is invalid".to_string(),
        ));
    }
    if classify_binary_path(Path::new(candidate)).is_none() {
        return Err(PageError::Storage(format!(
            "unsupported attachment format: {candidate}"
        )));
    }
    Ok(candidate.to_string())
}

fn check_import_cancelled(cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), PageError> {
    if cancelled() {
        Err(PageError::ImportCancelled)
    } else {
        Ok(())
    }
}

fn ensure_no_symlink_components(root: &Path, relative: &Path) -> Result<(), PageError> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(PageError::PathNotAccessible(format!(
                    "managed import path contains a symbolic link: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

struct StagedCopy {
    path: PathBuf,
    parent_identity: same_file::Handle,
    file_identity: same_file::Handle,
}

impl StagedCopy {
    fn is_current(&self) -> bool {
        self.path.parent().is_some_and(|parent| {
            same_file::Handle::from_path(parent)
                .is_ok_and(|current| current == self.parent_identity)
        }) && std::fs::symlink_metadata(&self.path).is_ok_and(|metadata| metadata.is_file())
            && same_file::Handle::from_path(&self.path)
                .is_ok_and(|current| current == self.file_identity)
    }
}

impl Drop for StagedCopy {
    fn drop(&mut self) {
        // A queued or failed import must never remove the name in a
        // replacement directory, or an unrelated file at the staged name.
        if self.is_current() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn staged_copy(
    source: &Path,
    parent: &Path,
    parent_identity: same_file::Handle,
) -> Result<StagedCopy, PageError> {
    if !parent.is_dir() || same_file::Handle::from_path(parent)? != parent_identity {
        return Err(PageError::PathNotAccessible(parent.display().to_string()));
    }
    let temp = parent.join(format!(".svode-import-{}.tmp", ulid::Ulid::new()));
    let source_file = File::open(source)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let staged = StagedCopy {
        path: temp,
        parent_identity,
        file_identity: same_file::Handle::from_file(target.try_clone()?)?,
    };
    {
        let mut writer = BufWriter::new(&mut target);
        io::copy(&mut BufReader::new(source_file), &mut writer)?;
        writer.flush()?;
    }
    target.sync_all()?;
    if !staged.is_current() {
        return Err(PageError::Recovery {
            cause: "managed import staging source changed".into(),
            paths: vec![staged.path.display().to_string()],
        });
    }
    Ok(staged)
}

fn publish_staged_copy(
    staged: &StagedCopy,
    owner: &Path,
    requested_name: &str,
) -> Result<(PathBuf, String), PageError> {
    if !staged.is_current() {
        return Err(PageError::SourceStale {
            path: staged.path.display().to_string(),
        });
    }
    let temp = &staged.path;
    let requested = Path::new(requested_name);
    let extension = requested.extension().and_then(|value| value.to_str());
    let stem = requested
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let projection = filename::project(stem);

    for _ in 0..=10_000 {
        let (target, _) = filename::allocate_available_path(owner, &projection, extension)?;
        match fs::hard_link(temp, &target) {
            Ok(()) => {
                let file_name = target
                    .file_name()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| PageError::PathNotAccessible(target.display().to_string()))?
                    .to_string();
                if staged.is_current()
                    && let Err(error) = fs::remove_file(temp)
                {
                    tracing::warn!(
                        temp = %temp.display(),
                        "managed import published but temp cleanup failed: {error}"
                    );
                }
                sync_directory(owner);
                return Ok((target, file_name));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(PageError::FileAlreadyExists(
        "could not allocate a portable attachment filename".to_string(),
    ))
}

fn sync_directory(path: &Path) {
    #[cfg(unix)]
    if let Err(error) = File::open(path).and_then(|directory| directory.sync_all()) {
        tracing::warn!(directory = %path.display(), "managed import directory sync failed: {error}");
    }
}

fn fingerprint_candidates(paths: &[PathBuf]) -> HashMap<PathBuf, Option<FileFingerprint>> {
    paths
        .iter()
        .map(|path| (path.clone(), file_fingerprint(path)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileFingerprint {
    Content(Vec<u8>),
    Metadata { len: u64, modified_nanos: u128 },
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let should_hash_content = path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "yaml" | "yml" | "json"
            )
        });
    if should_hash_content {
        return fs::read(path).ok().map(|bytes| {
            use sha2::{Digest, Sha256};
            FileFingerprint::Content(Sha256::digest(bytes).to_vec())
        });
    }
    let modified_nanos = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    Some(FileFingerprint::Metadata {
        len: metadata.len(),
        modified_nanos,
    })
}

fn changed_project_paths(
    before: &HashMap<PathBuf, Option<FileFingerprint>>,
    candidates: &[PathBuf],
    project: &Path,
) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for path in candidates {
        let after = file_fingerprint(path);
        if before.get(path).is_some_and(|value| *value == after)
            || before.get(path).is_none() && after.is_none()
        {
            continue;
        }
        if let Ok(relative) = repo_relative_from_base(project, path, RootMode::Reject) {
            paths.insert(relative);
        }
    }
    paths.into_iter().collect()
}

fn normalize_relative_display(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        ".".to_string()
    } else {
        path.to_string_lossy().replace('\\', "/")
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
