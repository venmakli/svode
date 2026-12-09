//! Structural workflows over the content tree: create, delete, move, rename,
//! nest, duplicate and the shape conversions.
//!
//! Each operation authorizes its touched-set, changes the source, rewrites the
//! links and relations it invalidates, republishes the derived projection and
//! hands the resulting history to the commit sink. The compound Page create
//! under a leaf Page, Collection create, the conversion of a leaf into a
//! Collection, rename and move roll back; the other intents keep their
//! existing partial outcomes.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::collections::engine::{self, CollectionSchema};
use crate::content_tree::policy::TreeIgnorePolicy;
use crate::git::access::ensure_mutation_paths_were_authorized;
use crate::git::path::{RootMode, normalize_repo_relative};
use crate::git::pending::{OperationId, StructuralChange, StructuralOp};
use crate::index::backlinks::{BacklinkIndex, ModifiedLinkSource, dedupe_modified_sources};
use crate::index::state::IndexRuntimeState;
use crate::index::update::{self, IndexUpdateState};
use crate::page::create::{
    PageCreate, PageCreateOutcome, PageParent, not_a_markdown_parent, resolve_page_parent,
};
use crate::page::dates::GitDateExecutor;
use crate::page::store::{self, Page};
use crate::page::templates::{PageTemplatePlan, TemplateSelection, prepare_page_template};
use crate::page::write::{SourceSnapshot, mapped_path};
use crate::page::{PageError, disk_spelling, ensure_path_in_space};

use super::commit::{StructuralCommitSink, schedule_structural_paths};
use super::move_parent::MovePlan;
use super::naming::{
    abs_page_path, basename, collection_schema_path, collection_schema_path_rel,
    grouped_abs_paths_by_space, normalize_rel_lossy, order_path, page_commit_name, page_entity,
    page_history_commit_name, page_history_name, page_in_sensitive_collection,
    page_paths_with_order, page_relocation, page_rename_op, rel_changed_path, root_path_for_head,
    same_parent,
};
use super::plan::{delete_mutation_paths, revalidate_backlink_plan};

/// Shared runtime a structural operation publishes into.
pub struct StructureRuntime<'a, E> {
    pub index: &'a IndexRuntimeState,
    pub updates: &'a IndexUpdateState<'a>,
    pub git_dates: Option<&'a E>,
    pub commits: Option<&'a dyn StructuralCommitSink>,
}

impl<E> Clone for StructureRuntime<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for StructureRuntime<'_, E> {}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteOutcome {
    /// The deleted path as addressed, in the disk spelling.
    #[serde(skip)]
    pub source_path: String,
    pub deleted_root: String,
    pub deleted_paths: Vec<String>,
    pub cascade_touched: Vec<String>,
    pub changed_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertToCollectionOutcome {
    pub old_path: String,
    pub collection_path: String,
    pub readme_path: String,
    pub schema_path: String,
    pub page: Page,
}

/// A folder Page turned into a leaf, with the service files removed together
/// with its directory.
#[derive(Debug, Clone)]
pub struct ConvertToLeafOutcome {
    /// The README of the folder Page as addressed, in the disk spelling.
    pub old_path: String,
    pub page: Page,
    pub removed_paths: Vec<PathBuf>,
}

pub struct CollectionCreate {
    pub space: String,
    pub parent_path: Option<String>,
    pub title: String,
    pub body: Option<String>,
    pub icon: Option<String>,
    pub description: Option<String>,
    pub cover: Option<store::Cover>,
    pub schema: CollectionSchema,
    pub allocate_unique_title: bool,
    pub project: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionCreateOutcome {
    pub collection_path: String,
    pub collection: Page,
    pub schema: CollectionSchema,
    pub changed_paths: Vec<PathBuf>,
}

fn push_unique_path(paths: &mut Vec<String>, path: String) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

/// Record the same structural op in every Space whose sources were rewritten.
async fn schedule_modified_source_spaces<E: GitDateExecutor>(
    runtime: StructureRuntime<'_, E>,
    project_path: Option<&str>,
    modified: &[ModifiedLinkSource],
    change: &StructuralChange,
) {
    let (Some(commits), Some(project)) = (
        runtime.commits,
        project_path.filter(|path| !path.is_empty()),
    ) else {
        return;
    };
    let project = Path::new(project);
    let mut by_space: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for item in modified {
        match runtime
            .index
            .space_path_of(project, item.space_id.as_deref())
            .await
        {
            Ok(space_path) => by_space
                .entry(space_path.clone())
                .or_default()
                .push(space_path.join(&item.path)),
            Err(error) => tracing::warn!("schedule modified backlink source failed: {error}"),
        }
    }
    for (space_path, paths) in by_space {
        commits.schedule(project, &space_path, change.companion(), paths);
    }
}

async fn ensure_backlinks_before_structural(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    project_path: Option<&str>,
) {
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        return;
    };
    if let Err(error) = state
        .ensure_backlinks_for_request(Path::new(project), Some(updates))
        .await
    {
        tracing::warn!("pre-structural backlink rebuild failed: {error}");
    }
}

fn moved_child_old_path(new_child: &str, old_root: &str, new_root: &str) -> String {
    if new_child == new_root {
        return old_root.to_string();
    }
    let prefix = format!("{}/", new_root.trim_end_matches('/'));
    match new_child.strip_prefix(&prefix) {
        Some(rest) if old_root.is_empty() => rest.to_string(),
        Some(rest) => format!("{}/{}", old_root.trim_end_matches('/'), rest),
        None => old_root.to_string(),
    }
}

/// Rewrite the links inside the single source that moved.
async fn rebase_project_source_after_move<E: GitDateExecutor>(
    runtime: StructureRuntime<'_, E>,
    project_path: Option<&str>,
    space: &str,
    space_id: Option<&str>,
    old_path: &str,
    new_path: &str,
    context: &str,
    publish_projection: bool,
) -> Result<Vec<ModifiedLinkSource>, PageError> {
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        return Ok(Vec::new());
    };
    let Some(source) = runtime
        .index
        .rebase_source_links_project(
            Path::new(project),
            space_id,
            old_path,
            new_path,
            Some(runtime.updates),
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    if publish_projection {
        let _ = update::publish_paths_or_repair(
            runtime.index,
            runtime.updates,
            runtime.git_dates,
            project_path,
            space,
            vec![Path::new(space).join(new_path)],
            context,
        )
        .await;
    }
    Ok(vec![source])
}

/// [`rebase_project_source_after_move`] for the conversions that keep their
/// applied change when the rebase fails.
async fn rebase_project_source_after_move_or_warn<E: GitDateExecutor>(
    runtime: StructureRuntime<'_, E>,
    project_path: Option<&str>,
    space: &str,
    space_id: Option<&str>,
    old_path: &str,
    new_path: &str,
    context: &str,
    publish_projection: bool,
) -> Vec<ModifiedLinkSource> {
    rebase_project_source_after_move(
        runtime,
        project_path,
        space,
        space_id,
        old_path,
        new_path,
        context,
        publish_projection,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!("{context}: source link rebase failed for {new_path}: {error}");
        Vec::new()
    })
}

/// Rewrite the links inside every source of a moved folder.
pub(crate) async fn rebase_project_source_tree_after_move<E: GitDateExecutor>(
    runtime: StructureRuntime<'_, E>,
    project_path: Option<&str>,
    space: &str,
    space_id: Option<&str>,
    old_root: &str,
    new_root: &str,
    context: &str,
) -> Result<Vec<ModifiedLinkSource>, PageError> {
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        return Ok(Vec::new());
    };
    let state = runtime.index;
    let root = Path::new(space);
    let files = crate::content_tree::collect_markdown_paths(
        root,
        &root.join(new_root),
        &TreeIgnorePolicy::from_space_root(root),
    )?;
    let mut modified = Vec::new();
    let mut deleted = Vec::new();
    let mut updated = Vec::new();
    let old_root_abs = root.join(old_root);
    let new_root_abs = root.join(new_root);
    for file in files {
        let new_rel = normalize_rel_lossy(file.strip_prefix(root).unwrap_or(&file));
        let old_rel = moved_child_old_path(&new_rel, old_root, new_root);
        deleted.push(old_rel.clone());
        updated.push(new_rel.clone());
        let _ = state
            .remove_file_backlinks(Path::new(project), space_id, &old_rel)
            .await;
        let old_abs = root.join(&old_rel);
        let new_abs = root.join(&new_rel);
        let content = fs::read_to_string(&new_abs)?;
        let rebased = crate::index::backlinks::rebase_source_links_between_moved_tree(
            &content,
            &old_abs,
            &new_abs,
            &old_root_abs,
            &new_root_abs,
        );
        let rebased = crate::page::frontmatter::rebase_cover_in_moved_tree(
            &rebased,
            root,
            &old_root_abs,
            &new_root_abs,
        )?;
        if rebased != content {
            runtime.updates.recheck_current_short_sources().await?;
            fs::write(&new_abs, rebased)?;
            modified.push(ModifiedLinkSource {
                space_id: space_id.map(ToString::to_string),
                path: new_rel.clone(),
            });
        }
        let _ = state
            .update_file_backlinks(Path::new(project), space_id, &new_rel)
            .await;
    }
    let _ = update::publish_paths_or_repair(
        state,
        runtime.updates,
        runtime.git_dates,
        project_path,
        space,
        deleted
            .iter()
            .chain(&updated)
            .map(|path| Path::new(space).join(path))
            .collect(),
        context,
    )
    .await;
    if let Err(error) = update::rebase_space_collection_schema_manifest(
        state,
        runtime.updates,
        root,
        old_root,
        new_root,
    )
    .await
    {
        tracing::warn!("{context}: rebase collection schema manifest failed: {error}");
    }
    Ok(modified)
}

/// Space without an open Project: rebase against the Space-local backlink index.
pub(crate) fn rebase_legacy_source_after_move(
    space: &str,
    backlinks: &BacklinkIndex,
    old_path: &str,
    new_path: &str,
) -> Result<bool, PageError> {
    let root = Path::new(space);
    let path = root.join(new_path);
    if !path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(&path)?;
    let updated = crate::index::backlinks::rebase_source_links(&content, old_path, new_path);
    backlinks.remove_file(old_path);
    if updated == content {
        let _ = backlinks.update_file(root, new_path);
        return Ok(false);
    }
    fs::write(path, updated)?;
    let _ = backlinks.update_file(root, new_path);
    Ok(true)
}

pub(crate) fn rebase_legacy_source_tree_after_move(
    space: &str,
    backlinks: &BacklinkIndex,
    old_root: &str,
    new_root: &str,
) -> Result<(), PageError> {
    let root = Path::new(space);
    let files = crate::content_tree::collect_markdown_paths(
        root,
        &root.join(new_root),
        &TreeIgnorePolicy::from_space_root(root),
    )?;
    let old_root_abs = root.join(old_root);
    let new_root_abs = root.join(new_root);
    for file in files {
        let new_rel = normalize_rel_lossy(file.strip_prefix(root).unwrap_or(&file));
        let old_rel = moved_child_old_path(&new_rel, old_root, new_root);
        let old_abs = root.join(&old_rel);
        let new_abs = root.join(&new_rel);
        backlinks.remove_file(&old_rel);
        let content = fs::read_to_string(&new_abs)?;
        let updated = crate::index::backlinks::rebase_source_links_between_moved_tree(
            &content,
            &old_abs,
            &new_abs,
            &old_root_abs,
            &new_root_abs,
        );
        let updated = crate::page::frontmatter::rebase_cover_in_moved_tree(
            &updated,
            root,
            &old_root_abs,
            &new_root_abs,
        )?;
        if updated != content {
            fs::write(&new_abs, updated)?;
        }
        let _ = backlinks.update_file(root, &new_rel);
    }
    Ok(())
}

pub async fn delete<E: GitDateExecutor>(
    space: &str,
    path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<DeleteOutcome, PageError> {
    ensure_path_in_space(space, path)?;
    let path: &str = &disk_spelling(space, path);
    let planned = delete_mutation_paths(space, project_path, path)?;
    ensure_mutation_paths_were_authorized(&planned)?;
    let state = runtime.index;
    let backlink_index = state.backlinks_for_space_dir(Path::new(space)).await;
    runtime.updates.recheck_current_short_sources().await?;
    let deleted = store::delete_with_project(
        space,
        path,
        Some(&backlink_index),
        project_path.filter(|path| !path.is_empty()),
    )?;
    let cascade_touched_by_space =
        super::naming::grouped_abs_paths_by_space(project_path, space, &deleted.cascade_touched);
    let cascade_touched = deleted
        .cascade_touched
        .iter()
        .map(|path| rel_changed_path(space, path))
        .collect::<Vec<_>>();
    let mut changed_paths = Vec::new();
    for deleted_path in &deleted.deleted_paths {
        push_unique_path(&mut changed_paths, deleted_path.clone());
    }
    push_unique_path(&mut changed_paths, deleted.deleted_root.clone());
    for touched in &cascade_touched {
        push_unique_path(&mut changed_paths, touched.clone());
    }

    if let Some(project) = project_path.filter(|path| !path.is_empty()) {
        let mut needs_reindex = false;
        for deleted_path in &deleted.deleted_paths {
            if let Err(error) = update::publish_managed_path(
                state,
                runtime.updates,
                runtime.git_dates,
                Path::new(project),
                &Path::new(space).join(deleted_path),
            )
            .await
            {
                tracing::warn!("index delete failed for {deleted_path}: {error}");
                needs_reindex = true;
            }
        }
        if needs_reindex {
            update::repair_space_dir(state, runtime.updates, runtime.git_dates, space).await;
        } else {
            for (owner_space, paths) in &cascade_touched_by_space {
                let _ = update::publish_paths_or_repair(
                    state,
                    runtime.updates,
                    runtime.git_dates,
                    Some(project),
                    &owner_space.to_string_lossy(),
                    paths.clone(),
                    "delete_content",
                )
                .await;
            }
        }
    } else {
        update::repair_space_dir(state, runtime.updates, runtime.git_dates, space).await;
    }

    if runtime.commits.is_some() {
        let mut paths_by_space = cascade_touched_by_space;
        paths_by_space
            .entry(PathBuf::from(space))
            .or_default()
            .extend(page_paths_with_order(
                space,
                [abs_page_path(space, &deleted.deleted_root)],
            ));
        for (owner_space, paths) in
            super::naming::grouped_abs_paths_by_space(project_path, space, &deleted.routing_touched)
        {
            paths_by_space.entry(owner_space).or_default().extend(paths);
        }
        let change = StructuralChange::new(StructuralOp::Delete(page_commit_name(space, path)));
        for (owner_space, paths) in paths_by_space {
            schedule_structural_paths(
                runtime.commits,
                project_path,
                &owner_space.to_string_lossy(),
                change.clone(),
                paths,
            );
        }
    }

    Ok(DeleteOutcome {
        source_path: path.to_string(),
        deleted_root: deleted.deleted_root,
        deleted_paths: deleted.deleted_paths,
        cascade_touched,
        changed_paths,
    })
}

pub fn create_folder(
    space: &str,
    parent_path: Option<&str>,
    name: &str,
    project_path: Option<&str>,
    commits: Option<&dyn StructuralCommitSink>,
) -> Result<String, PageError> {
    ensure_path_in_space(space, parent_path.unwrap_or_default())?;
    let parent_path = parent_path.map(|parent| disk_spelling(space, parent));
    let folder_path = store::create_folder(space, parent_path.as_deref(), name)?;
    schedule_structural_paths(
        commits,
        project_path,
        space,
        StructuralChange::new(StructuralOp::Create(page_commit_name(space, &folder_path)))
            .creating(page_entity(space, &folder_path)),
        page_paths_with_order(space, [abs_page_path(space, &folder_path)]),
    );
    Ok(folder_path)
}

/// Resolve the requested create parent directory, and whether it is a leaf
/// Page the create materializes as that directory.
pub(crate) fn resolved_create_parent(
    space: &str,
    requested: Option<&str>,
) -> Result<(Option<String>, bool), PageError> {
    let Some(requested) = requested.map(str::trim).filter(|path| !path.is_empty()) else {
        return Ok((None, false));
    };
    match resolve_page_parent(space, requested)? {
        PageParent::Directory(directory) => Ok((Some(directory), false)),
        PageParent::Leaf { folder, .. } => Ok((Some(folder), true)),
        PageParent::NotPage(_) => Err(not_a_markdown_parent()),
    }
}

/// Structural history the steps of a compound operation register, held back
/// until the whole operation succeeds, so a failed one records none.
pub(crate) struct HeldCommits<'a> {
    sink: &'a dyn StructuralCommitSink,
    held: std::sync::Mutex<Vec<(PathBuf, PathBuf, StructuralChange, Vec<PathBuf>)>>,
}

impl<'a> HeldCommits<'a> {
    pub(crate) fn new(sink: &'a dyn StructuralCommitSink) -> Self {
        Self {
            sink,
            held: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn release(self) {
        let held = self
            .held
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (project, space, change, paths) in held {
            self.sink.schedule(&project, &space, change, paths);
        }
    }
}

impl StructuralCommitSink for HeldCommits<'_> {
    fn schedule(
        &self,
        project: &Path,
        space: &Path,
        change: StructuralChange,
        paths: Vec<PathBuf>,
    ) {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((project.to_path_buf(), space.to_path_buf(), change, paths));
    }

    fn commit_now<'b>(
        &'b self,
        project: &'b Path,
        space: &'b Path,
        paths: Vec<PathBuf>,
        message: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'b>> {
        self.sink.commit_now(project, space, paths, message)
    }
}

/// Create a Page under the requested parent, resolved by the parent rule of
/// Page create. A leaf Page parent first becomes a folder Page by the
/// conversion step of a move under a leaf, with all its effects; the
/// conversion and the create are one operation: one authorized touched set,
/// one snapshot, one rollback, and history registered once everything
/// succeeded.
pub async fn create_page<E, F, Fut, Err>(
    request: PageCreate,
    runtime: StructureRuntime<'_, E>,
    authorize: F,
) -> Result<PageCreateOutcome, Err>
where
    E: GitDateExecutor,
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError>,
{
    ensure_path_in_space(
        &request.space,
        request.parent_path.as_deref().unwrap_or_default(),
    )
    .map_err(Err::from)?;
    let space = request.space.clone();
    let project = request.project.clone();
    let operation = OperationId::next();
    let outcome = create_page_step(
        request,
        store::SourceNames::File,
        runtime,
        operation,
        authorize,
    )
    .await?;
    schedule_created_page(
        runtime.commits,
        project.as_deref(),
        &space,
        &outcome,
        operation,
    )
    .await
    .map_err(Err::from)?;
    Ok(outcome)
}

/// The agent create shares the ordinary Page operation when bypassing a
/// template. An instantiation authorizes the entire planned tree before
/// writing and uses the same history and projection owners as Page create.
pub async fn create_page_with_template<E, F, Fut, Err>(
    request: PageCreate,
    selection: TemplateSelection,
    runtime: StructureRuntime<'_, E>,
    authorize: F,
) -> Result<PageCreateOutcome, Err>
where
    E: GitDateExecutor,
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError>,
{
    let plan = match prepare_page_template(&request, &selection).map_err(Err::from)? {
        PageTemplatePlan::Ordinary(warning) => {
            let mut outcome = create_page(request, runtime, authorize).await?;
            outcome.page.warnings.extend(warning);
            return Ok(outcome);
        }
        PageTemplatePlan::Instantiate(plan) => plan,
    };
    let authorized = authorize(plan.paths.clone()).await?;
    let space = &request.space;
    let mut outcome = crate::git::access::scope_authorized_mutation_paths(
        authorized,
        async {
            runtime
                .updates
                .recheck_current_short_sources()
                .await
                .map_err(PageError::from)
                .map_err(Err::from)?;
            crate::page::naming::with_document_name_lock(space, || {
                let stale = || PageError::SourceStale {
                    path: request.parent_path.clone().unwrap_or_default(),
                };
                let PageTemplatePlan::Instantiate(current) =
                    prepare_page_template(&request, &selection)?
                else {
                    return Err(stale());
                };
                if current.paths != plan.paths || current.source.root_abs != plan.source.root_abs {
                    return Err(stale());
                }
                current.apply(space)
            })
            .map_err(Err::from)
        },
        |error| Err::from(PageError::from(error)),
    )
    .await?;
    crate::page::create::publish_created_page(
        &request,
        runtime.index,
        runtime.updates,
        runtime.git_dates,
        &mut outcome,
    )
    .await;
    schedule_created_page(
        runtime.commits,
        request.project.as_deref(),
        space,
        &outcome,
        OperationId::next(),
    )
    .await
    .map_err(Err::from)?;
    Ok(outcome)
}

/// The Page create of [`create_page`] and of a Collection create, without
/// the history of the created Page: the conversion of a leaf parent shares
/// the identity `operation` and registers through `runtime` only once the
/// create succeeded.
async fn create_page_step<E, F, Fut, Err>(
    request: PageCreate,
    names: store::SourceNames,
    runtime: StructureRuntime<'_, E>,
    operation: OperationId,
    authorize: F,
) -> Result<PageCreateOutcome, Err>
where
    E: GitDateExecutor,
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError>,
{
    crate::page::create::ensure_title(&request).map_err(Err::from)?;
    let requested = request
        .parent_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let leaf = match requested {
        Some(requested) => {
            match resolve_page_parent(&request.space, requested).map_err(Err::from)? {
                PageParent::Leaf { leaf, folder } => Some((leaf, folder)),
                PageParent::Directory(_) | PageParent::NotPage(_) => None,
            }
        }
        None => None,
    };
    let Some((leaf, folder)) = leaf else {
        return crate::page::create::create_with_source_names(
            request,
            names,
            runtime.index,
            runtime.updates,
            runtime.git_dates,
            authorize,
        )
        .await;
    };
    // Authorization runs before any source change; its failure is returned
    // to the caller exactly as the caller produced it.
    let mut denied = None;
    let denied_slot = &mut denied;
    let result = create_page_under_leaf(
        request,
        &leaf,
        &folder,
        names,
        runtime,
        operation,
        move |paths| async move {
            authorize(paths).await.map_err(|error| {
                *denied_slot = Some(error);
                PageError::General("Page create authorization failed".into())
            })
        },
    )
    .await;
    match (result, denied) {
        (_, Some(error)) => Err(error),
        (result, None) => result.map_err(Err::from),
    }
}

/// Convert the leaf Page `leaf` into the folder Page `folder`, then create
/// in it. The touched set of both steps, with the link sources of every
/// Space the conversion rewrites, is authorized and captured before the
/// first write; a failure of any step restores it byte for byte and removes
/// the folder of the conversion.
async fn create_page_under_leaf<E, F, Fut>(
    request: PageCreate,
    leaf: &str,
    folder: &str,
    names: store::SourceNames,
    runtime: StructureRuntime<'_, E>,
    operation: OperationId,
    authorize: F,
) -> Result<PageCreateOutcome, PageError>
where
    E: GitDateExecutor,
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, PageError>>,
{
    let state = runtime.index;
    let space = request.space.clone();
    let project_path = request.project.clone();
    let project_path = project_path.as_deref();
    let root = Path::new(&space);
    let readme = format!("{folder}/README.md");
    let backlinks = state.backlinks_for_space_dir(root).await;
    ensure_backlinks_before_structural(state, runtime.updates, project_path).await;
    let mut planned = super::plan::move_mutation_paths_with_updates(
        state,
        &space,
        project_path,
        leaf,
        &readme,
        Some(runtime.updates),
    )
    .await?;
    planned.extend(
        move_snapshot_paths(
            state,
            runtime.updates,
            &backlinks,
            &space,
            project_path,
            leaf,
            &readme,
        )
        .await?,
    );
    planned.extend(crate::page::create::mutation_paths(&request, Some(folder))?);
    planned.sort();
    planned.dedup();
    let authorized = authorize(planned.clone()).await?;
    let sources = planned
        .into_iter()
        .filter(|path| !path.is_dir())
        .collect::<Vec<_>>();
    let mut snapshot = SourceSnapshot::capture(&sources, None)?;
    let held = runtime.commits.map(HeldCommits::new);
    let steps = StructureRuntime {
        commits: held.as_ref().map(|held| held as &dyn StructuralCommitSink),
        ..runtime
    };
    let folder_abs = root.join(folder);
    let mut wrote = false;
    let applied = crate::git::access::scope_authorized_mutation_paths(
        authorized.clone(),
        async {
            runtime.updates.recheck_current_short_sources().await?;
            wrote = true;
            if let Err(error) = convert_to_folder_with_publication(
                &space,
                leaf,
                project_path,
                steps,
                true,
                operation,
            )
            .await
            {
                // A directory that already has the name is not this create's.
                if !matches!(&error, PageError::FileAlreadyExists(path) if path == folder) {
                    snapshot.track_created(folder_abs.join("README.md"));
                    snapshot.track_created_dir(folder_abs.clone());
                }
                return Err(conversion_step_cause(error));
            }
            snapshot.track_created(folder_abs.join("README.md"));
            snapshot.track_created_dir(folder_abs.clone());
            #[cfg(test)]
            crate::page::write::checkpoint("create_parent_folder")?;
            let created = crate::page::create::create_with_source_names(
                PageCreate {
                    parent_path: Some(folder.to_string()),
                    ..request
                },
                names,
                state,
                runtime.updates,
                runtime.git_dates,
                |paths| async move {
                    ensure_mutation_paths_were_authorized(&paths)?;
                    Ok::<_, PageError>(authorized)
                },
            )
            .await
            .map_err(conversion_step_cause)?;
            snapshot.track_created(root.join(&created.page.path));
            let mut changed_paths = snapshot.changes()?;
            changed_paths.extend(created.changed_paths);
            changed_paths.sort();
            changed_paths.dedup();
            Ok(PageCreateOutcome {
                page: created.page,
                changed_paths,
            })
        },
        PageError::from,
    )
    .await;
    match applied {
        Ok(outcome) => {
            if let Some(held) = held {
                held.release();
            }
            Ok(outcome)
        }
        Err(error) if !wrote => Err(error),
        Err(error) => {
            let error = snapshot.rollback_current(error, runtime.updates).await;
            if wrote {
                republish_after_rollback(runtime, project_path, &space, &sources).await;
            }
            Err(error)
        }
    }
}

/// History of a created Page once its whole operation succeeded: its own
/// Space registers the creation with every file the operation changed there,
/// other Spaces companions of the same operation. A create that allocated a
/// `unique_id` registers its own Space as content changes instead.
async fn schedule_created_page(
    commits: Option<&dyn StructuralCommitSink>,
    project_path: Option<&str>,
    space: &str,
    outcome: &PageCreateOutcome,
    operation: OperationId,
) -> Result<(), PageError> {
    let Some(commits) = commits else {
        return Ok(());
    };
    let path = outcome.page.path.as_str();
    let change = StructuralChange::of(
        operation,
        StructuralOp::Create(page_commit_name(space, path)),
    )
    .creating(page_entity(space, path));
    let mut own = page_paths_with_order(space, [abs_page_path(space, path)]);
    for (owner, paths) in grouped_abs_paths_by_space(project_path, space, &outcome.changed_paths) {
        if owner == Path::new(space) {
            own.extend(paths);
        } else {
            schedule_structural_paths(
                Some(commits),
                project_path,
                &owner.to_string_lossy(),
                change.companion(),
                paths,
            );
        }
    }
    if engine::unique_id_schema_path_for_item(space, path)?.is_some() {
        own.extend(engine::unique_id_mutation_paths_for_item(space, path)?);
        own.sort();
        own.dedup();
        let message = if page_in_sensitive_collection(space, path) {
            "Create collection entry with unique_id".to_string()
        } else {
            format!("Create {} with unique_id", basename(path))
        };
        record_unique_id_changes(commits, project_path, space, own, message).await;
    } else {
        own.sort();
        own.dedup();
        schedule_structural_paths(Some(commits), project_path, space, change, own);
    }
    Ok(())
}

/// Mark the Collection directory and the files its conversion writes as
/// created by this operation.
fn track_collection_dir(snapshot: &mut SourceSnapshot, space: &str, collection_path: &str) {
    let dir = Path::new(space).join(collection_path);
    snapshot.track_created(dir.join("README.md"));
    snapshot.track_created(collection_schema_path(space, collection_path));
    snapshot.track_created_dir(dir);
}

/// Compound create: Page, folder conversion and initial schema succeed together
/// or the Space is restored to its previous shape. Every step after the first
/// write runs under one snapshot of the planned touched set; a failure
/// restores it byte for byte and removes only the paths this create observed
/// itself create, then brings the projection back to the restored sources.
pub async fn create_collection<E, F, Fut, Err>(
    request: CollectionCreate,
    runtime: StructureRuntime<'_, E>,
    authorize: F,
) -> Result<CollectionCreateOutcome, Err>
where
    E: GitDateExecutor,
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError>,
{
    ensure_path_in_space(
        &request.space,
        request.parent_path.as_deref().unwrap_or_default(),
    )
    .map_err(Err::from)?;
    let (parent, converts_parent) =
        resolved_create_parent(&request.space, request.parent_path.as_deref())
            .map_err(Err::from)?;
    let planned = store::planned_collection_source(
        &request.space,
        parent.as_deref(),
        &request.title,
        request.allocate_unique_title,
    )
    .map_err(Err::from)?;
    let collection_path = planned
        .path
        .strip_suffix(".md")
        .ok_or_else(|| {
            Err::from(PageError::General(
                "Collection Page must be Markdown".into(),
            ))
        })?
        .to_string();
    let prepared_schema = engine::prepare_initial_collection_schema(
        &request.space,
        &collection_path,
        request.schema,
        request.project.as_deref(),
    )
    .map_err(|error| Err::from(PageError::from(error)))?;
    let schema_paths = prepared_schema.paths().to_vec();
    let root = Path::new(&request.space);
    // Directories the create makes. Their files are not captured as absent:
    // they belong to the create only once it observes itself create them.
    let created_roots = [
        Some(root.join(&collection_path)),
        parent
            .as_deref()
            .filter(|_| converts_parent)
            .map(|parent| root.join(parent)),
    ];
    let mut captured = None;
    let captured_slot = &mut captured;
    let authorization_space = request.space.clone();
    let operation = OperationId::next();
    let held = runtime.commits.map(HeldCommits::new);
    let steps = StructureRuntime {
        commits: held.as_ref().map(|held| held as &dyn StructuralCommitSink),
        ..runtime
    };
    // The snapshot is taken from the authorized plan of the Page create,
    // right before its first write.
    let page = create_page_step(
        PageCreate {
            space: request.space.clone(),
            parent_path: parent.clone(),
            title: planned.title,
            body: request.body,
            icon: request.icon.map(Some),
            description: request.description.map(Some),
            cover: request.cover.map(Some),
            properties: None,
            contextual_defaults: false,
            allocate_unique_title: false,
            as_readme: false,
            project: request.project.clone(),
            publish_projection: false,
        },
        store::SourceNames::FileAndDirectory,
        steps,
        operation,
        |mut paths| {
            paths.extend(schema_paths);
            paths.push(PathBuf::from(&authorization_space));
            paths.sort();
            paths.dedup();
            async move {
                let authorized = authorize(paths.clone()).await?;
                let sources = paths
                    .into_iter()
                    .filter(|path| {
                        !path.is_dir()
                            && !created_roots
                                .iter()
                                .flatten()
                                .any(|created| path.starts_with(created))
                    })
                    .collect::<Vec<_>>();
                let snapshot = SourceSnapshot::capture(&sources, None).map_err(Err::from)?;
                *captured_slot = Some((snapshot, sources));
                Ok(authorized)
            }
        },
    )
    .await;
    let page = match page {
        Ok(page) => page,
        // The Page create restored its own touched set.
        Err(error) => {
            if let Some((_, sources)) = &captured {
                republish_after_rollback(
                    runtime,
                    request.project.as_deref(),
                    &request.space,
                    sources,
                )
                .await;
            }
            return Err(error);
        }
    };
    let (mut snapshot, sources) = captured.ok_or_else(|| {
        Err::from(PageError::General(
            "Collection create wrote without a snapshot".into(),
        ))
    })?;
    snapshot.track_created(root.join(&page.page.path));
    if converts_parent && let Some(parent) = parent.as_deref() {
        snapshot.track_created(root.join(parent).join("README.md"));
        snapshot.track_created_dir(root.join(parent));
    }
    let applied = async {
        if page.page.path != planned.path {
            return Err(PageError::General(
                "Collection create plan changed before execution".into(),
            ));
        }
        #[cfg(test)]
        crate::page::write::checkpoint("collection_page")?;
        let conversion = match convert_to_collection_with_publication(
            &request.space,
            &page.page.path,
            request.project.as_deref(),
            steps,
            false,
        )
        .await
        {
            Ok(conversion) => conversion,
            Err(error) => {
                // A directory that already has the name is not this create's.
                if !matches!(&error, PageError::FileAlreadyExists(path) if *path == collection_path)
                {
                    track_collection_dir(&mut snapshot, &request.space, &collection_path);
                }
                return Err(error);
            }
        };
        track_collection_dir(&mut snapshot, &request.space, &collection_path);
        #[cfg(test)]
        crate::page::write::checkpoint("collection_convert")?;
        runtime.updates.recheck_current_short_sources().await?;
        let schema_outcome = prepared_schema.apply().map_err(PageError::from)?;
        #[cfg(test)]
        crate::page::write::checkpoint("collection_schema")?;
        Ok((conversion, schema_outcome))
    }
    .await;
    let (conversion, schema_outcome) = match applied {
        Ok(applied) => applied,
        Err(error) => {
            let error = snapshot.rollback_current(error, runtime.updates).await;
            republish_after_rollback(
                runtime,
                request.project.as_deref(),
                &request.space,
                &sources,
            )
            .await;
            return Err(Err::from(error));
        }
    };
    if let Some(held) = held {
        held.release();
    }
    update::publish_tree_or_repair(
        runtime.index,
        runtime.updates,
        runtime.git_dates,
        request.project.as_deref(),
        &request.space,
        &collection_path,
        "create_collection",
    )
    .await;
    let mut changed_paths = page.changed_paths;
    changed_paths.extend(schema_outcome.changed_paths);
    changed_paths.push(abs_page_path(&request.space, &conversion.readme_path));
    changed_paths.push(collection_schema_path(&request.space, &collection_path));
    changed_paths.sort();
    changed_paths.dedup();
    let change = StructuralChange::of(
        operation,
        StructuralOp::Create(page_history_commit_name(
            &request.space,
            &conversion.readme_path,
        )),
    )
    .creating(page_entity(&request.space, &conversion.readme_path));
    for (owner, paths) in
        grouped_abs_paths_by_space(request.project.as_deref(), &request.space, &changed_paths)
    {
        let change = if owner == Path::new(&request.space) {
            change.clone()
        } else {
            change.companion()
        };
        schedule_structural_paths(
            runtime.commits,
            request.project.as_deref(),
            &owner.to_string_lossy(),
            change,
            paths,
        );
    }
    // Name allocation warnings of the written Page describe the Collection
    // that the conversion made of it.
    let mut collection = conversion.page;
    collection
        .warnings
        .extend(page.page.warnings.into_iter().map(|mut warning| {
            if warning.path.as_deref() == Some(page.page.path.as_str()) {
                warning.path = Some(conversion.readme_path.clone());
            }
            warning
        }));
    Ok(CollectionCreateOutcome {
        collection_path,
        collection,
        schema: schema_outcome.value,
        changed_paths,
    })
}

/// A leaf Page turned into a folder Page.
#[derive(Debug, Clone)]
pub struct ConvertToFolderOutcome {
    /// The leaf, in the disk spelling.
    pub old_path: String,
    pub page: Page,
}

pub async fn convert_to_folder<E: GitDateExecutor>(
    space: &str,
    file_path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<ConvertToFolderOutcome, PageError> {
    ensure_path_in_space(space, file_path)?;
    let file_path: &str = &disk_spelling(space, file_path);
    let page = convert_to_folder_with_publication(
        space,
        file_path,
        project_path,
        runtime,
        true,
        OperationId::next(),
    )
    .await?;
    Ok(ConvertToFolderOutcome {
        old_path: file_path.to_string(),
        page,
    })
}

async fn convert_to_folder_with_publication<E: GitDateExecutor>(
    space: &str,
    file_path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
    publish_projection: bool,
    operation: OperationId,
) -> Result<Page, PageError> {
    let state = runtime.index;
    let backlinks = state.backlinks_for_space_dir(Path::new(space)).await;
    ensure_backlinks_before_structural(state, runtime.updates, project_path).await;
    revalidate_backlink_plan(
        state,
        runtime.updates,
        space,
        project_path,
        file_path,
        false,
    )
    .await?;
    let project_aware = project_path.filter(|path| !path.is_empty()).is_some();
    runtime.updates.recheck_current_short_sources().await?;
    let converted = store::convert_page_to_folder(
        Path::new(space),
        file_path,
        if project_aware {
            None
        } else {
            Some(&backlinks)
        },
    )?;
    let folder_root = root_path_for_head(&converted.path);
    let old_leaf = format!("{folder_root}.md");
    let change = StructuralChange::of(
        operation,
        StructuralOp::ConvertToFolder(page_history_commit_name(space, &converted.path)),
    )
    .relocating(page_relocation(space, &old_leaf, &converted.path));
    if let Some(project) = project_path.filter(|path| !path.is_empty()) {
        let project = Path::new(project);
        let target_space_id = state.space_id_for_dir(Path::new(space)).await;
        let mut modified = state
            .update_links_on_rename_project(
                runtime.updates,
                runtime.git_dates,
                project,
                target_space_id.as_deref(),
                &old_leaf,
                &converted.path,
                None,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("cross-space convert-to-folder backlink rewrite failed: {error}");
                Vec::new()
            });
        modified.extend(
            rebase_project_source_after_move_or_warn(
                runtime,
                project_path,
                space,
                target_space_id.as_deref(),
                &old_leaf,
                &converted.path,
                "convert_to_folder",
                publish_projection,
            )
            .await,
        );
        let modified = dedupe_modified_sources(modified);
        schedule_modified_source_spaces(runtime, project_path, &modified, &change).await;
        let _ = state
            .remove_file_backlinks(project, target_space_id.as_deref(), &old_leaf)
            .await;
        let _ = state
            .update_file_backlinks(project, target_space_id.as_deref(), &converted.path)
            .await;
    } else {
        let _ = rebase_legacy_source_after_move(space, &backlinks, &old_leaf, &converted.path);
    }
    if publish_projection {
        let _ = update::publish_paths_or_repair(
            state,
            runtime.updates,
            runtime.git_dates,
            project_path,
            space,
            std::slice::from_ref(&old_leaf)
                .iter()
                .chain(std::slice::from_ref(&converted.path))
                .map(|path| Path::new(space).join(path))
                .collect(),
            "convert_to_folder",
        )
        .await;
    }
    schedule_structural_paths(
        runtime.commits,
        project_path,
        space,
        change,
        page_paths_with_order(
            space,
            [
                abs_page_path(space, &old_leaf),
                abs_page_path(space, &converted.path),
            ],
        ),
    );
    Ok(converted)
}

pub async fn convert_to_leaf<E: GitDateExecutor>(
    space: &str,
    file_path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<ConvertToLeafOutcome, PageError> {
    ensure_path_in_space(space, file_path)?;
    let file_path: &str = &disk_spelling(space, file_path);
    convert_to_leaf_of(space, file_path, project_path, runtime, OperationId::next()).await
}

/// [`convert_to_leaf`] as a step of the structural operation `operation`.
async fn convert_to_leaf_of<E: GitDateExecutor>(
    space: &str,
    file_path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
    operation: OperationId,
) -> Result<ConvertToLeafOutcome, PageError> {
    let state = runtime.index;
    let backlinks = state.backlinks_for_space_dir(Path::new(space)).await;
    ensure_backlinks_before_structural(state, runtime.updates, project_path).await;
    revalidate_backlink_plan(
        state,
        runtime.updates,
        space,
        project_path,
        file_path,
        false,
    )
    .await?;
    let project_aware = project_path.filter(|path| !path.is_empty()).is_some();
    runtime.updates.recheck_current_short_sources().await?;
    let (converted, removed_files) = store::convert_page_to_leaf(
        Path::new(space),
        file_path,
        if project_aware {
            None
        } else {
            Some(&backlinks)
        },
    )?;
    let old_readme = converted
        .path
        .strip_suffix(".md")
        .map(|root| format!("{root}/README.md"))
        .unwrap_or_else(|| converted.path.clone());
    let change = StructuralChange::of(
        operation,
        StructuralOp::ConvertToLeaf(page_history_commit_name(space, &converted.path)),
    )
    .relocating(page_relocation(space, &old_readme, &converted.path));
    if let Some(project) = project_path.filter(|path| !path.is_empty()) {
        let project = Path::new(project);
        let target_space_id = state.space_id_for_dir(Path::new(space)).await;
        let mut modified = state
            .update_links_on_rename_project(
                runtime.updates,
                runtime.git_dates,
                project,
                target_space_id.as_deref(),
                &old_readme,
                &converted.path,
                None,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("cross-space convert-to-leaf backlink rewrite failed: {error}");
                Vec::new()
            });
        modified.extend(
            rebase_project_source_after_move_or_warn(
                runtime,
                project_path,
                space,
                target_space_id.as_deref(),
                &old_readme,
                &converted.path,
                "convert_to_leaf",
                true,
            )
            .await,
        );
        let modified = dedupe_modified_sources(modified);
        schedule_modified_source_spaces(runtime, project_path, &modified, &change).await;
        let _ = state
            .remove_file_backlinks(project, target_space_id.as_deref(), &old_readme)
            .await;
        let _ = state
            .update_file_backlinks(project, target_space_id.as_deref(), &converted.path)
            .await;
    } else {
        let _ = rebase_legacy_source_after_move(space, &backlinks, &old_readme, &converted.path);
    }
    let _ = update::publish_paths_or_repair(
        state,
        runtime.updates,
        runtime.git_dates,
        project_path,
        space,
        std::slice::from_ref(&old_readme)
            .iter()
            .chain(std::slice::from_ref(&converted.path))
            .map(|path| Path::new(space).join(path))
            .collect(),
        "convert_to_leaf",
    )
    .await;
    let removed_paths = removed_files
        .iter()
        .map(|path| abs_page_path(space, path))
        .collect::<Vec<_>>();
    schedule_structural_paths(
        runtime.commits,
        project_path,
        space,
        change,
        page_paths_with_order(
            space,
            [
                abs_page_path(space, &old_readme),
                abs_page_path(space, &converted.path),
            ]
            .into_iter()
            .chain(removed_paths.iter().cloned()),
        ),
    );
    Ok(ConvertToLeafOutcome {
        old_path: file_path.to_string(),
        page: converted,
        removed_paths,
    })
}

/// Make a Collection of `path` in place. A leaf first becomes a folder Page:
/// every step from that conversion on runs under one snapshot of the touched
/// set of its relocation, so a failed step restores the sources byte for
/// byte, brings the projection back to them and registers no history.
pub async fn convert_to_collection<E: GitDateExecutor>(
    space: &str,
    path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<ConvertToCollectionOutcome, PageError> {
    ensure_path_in_space(space, path)?;
    let path: &str = &disk_spelling(space, path);
    let old_path = normalize_repo_relative(path, RootMode::Reject)?;
    let source = Path::new(space).join(&old_path);
    let leaf_folder = old_path.strip_suffix(".md").filter(|_| {
        source.is_file()
            && !source
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("README.md"))
    });
    let Some(folder) = leaf_folder else {
        return convert_to_collection_with_publication(
            space,
            &old_path,
            project_path,
            runtime,
            true,
        )
        .await;
    };
    let backlinks = runtime
        .index
        .backlinks_for_space_dir(Path::new(space))
        .await;
    let (mut snapshot, captured) = move_snapshot(
        runtime.index,
        runtime.updates,
        &backlinks,
        space,
        project_path,
        &old_path,
        &format!("{folder}/README.md"),
    )
    .await?;
    let held = runtime.commits.map(HeldCommits::new);
    let steps = StructureRuntime {
        commits: held.as_ref().map(|held| held as &dyn StructuralCommitSink),
        ..runtime
    };
    match convert_to_collection_with_publication(space, &old_path, project_path, steps, true).await
    {
        Ok(outcome) => {
            if let Some(held) = held {
                held.release();
            }
            Ok(outcome)
        }
        Err(error) => {
            // A directory that already has the name is not this conversion's.
            if !matches!(&error, PageError::FileAlreadyExists(path) if *path == folder) {
                snapshot.track_created_dir(Path::new(space).join(folder));
            }
            // The snapshot holds the leaf, its README and the folder, so its
            // rollback reports only what stays changed.
            let error = match error {
                PageError::Recovery { cause, .. } => PageError::General(cause),
                error => error,
            };
            let wrote = snapshot.relocated();
            let error = snapshot.rollback_current(error, runtime.updates).await;
            if wrote {
                republish_after_rollback(runtime, project_path, space, &captured).await;
            }
            Err(error)
        }
    }
}

async fn convert_to_collection_with_publication<E: GitDateExecutor>(
    space: &str,
    path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
    publish_projection: bool,
) -> Result<ConvertToCollectionOutcome, PageError> {
    let old_path = normalize_repo_relative(path, RootMode::Reject)?;
    let operation = OperationId::next();
    let source_abs = Path::new(space).join(&old_path);
    let metadata = fs::metadata(&source_abs).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => PageError::FileNotFound(old_path.clone()),
        _ => PageError::Io(error),
    })?;

    runtime.updates.recheck_current_short_sources().await?;
    let (collection_path, readme_path, converted, source_moved) = if metadata.is_dir() {
        let schema_path = collection_schema_path(space, &old_path);
        if store::name_taken_portably(&schema_path, None)? {
            return Err(PageError::FileAlreadyExists(rel_changed_path(
                space,
                &schema_path,
            )));
        }
        if let Some(readme_name) = store::dir_readme_name(&source_abs) {
            let readme_path = format!("{old_path}/{readme_name}");
            let collection_path =
                store::convert_page_to_nested_collection(Path::new(space), &readme_path)?;
            let converted = store::read(space, &readme_path)?;
            (collection_path, readme_path, converted, false)
        } else {
            let converted = store::convert_bare_folder_to_collection(Path::new(space), &old_path)?;
            let readme_path = format!("{old_path}/README.md");
            (old_path.clone(), readme_path, converted, false)
        }
    } else if metadata.is_file() {
        let parent_schema = source_abs.parent().map(|parent| parent.join("schema.yaml"));
        let is_readme = source_abs
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("README.md"));
        if is_readme
            && let Some(schema) = parent_schema.as_ref()
            && store::name_taken_portably(schema, None)?
        {
            return Err(PageError::General(format!(
                "{old_path} is already a collection README.md; convert_to_collection cannot convert an existing collection"
            )));
        }
        if is_readme {
            let collection_path = Path::new(&old_path)
                .parent()
                .map(normalize_rel_lossy)
                .unwrap_or_default();
            store::convert_page_to_nested_collection(Path::new(space), &old_path)?;
            let converted = store::read(space, &old_path)?;
            (collection_path, old_path.clone(), converted, false)
        } else {
            let converted = convert_to_folder_with_publication(
                space,
                &old_path,
                project_path,
                runtime,
                publish_projection,
                operation,
            )
            .await?;
            #[cfg(test)]
            crate::page::write::checkpoint("convert_folder")?;
            let readme_path = converted.path.clone();
            let collection_path = Path::new(&readme_path)
                .parent()
                .map(normalize_rel_lossy)
                .ok_or_else(|| {
                    PageError::General("converted entry has no collection folder".to_string())
                })?;
            runtime.updates.recheck_current_short_sources().await?;
            store::convert_page_to_nested_collection(Path::new(space), &readme_path)?;
            #[cfg(test)]
            crate::page::write::checkpoint("convert_schema")?;
            let converted = store::read(space, &readme_path)?;
            (collection_path, readme_path, converted, true)
        }
    } else {
        return Err(PageError::General(format!(
            "path must reference a markdown document or folder: {old_path}"
        )));
    };

    if publish_projection {
        update::publish_tree_or_repair(
            runtime.index,
            runtime.updates,
            runtime.git_dates,
            project_path,
            space,
            &collection_path,
            "convert_to_collection",
        )
        .await;
    }
    #[cfg(test)]
    crate::page::write::checkpoint("convert_publish")?;
    if runtime.commits.is_some() {
        let mut paths = vec![
            abs_page_path(space, &readme_path),
            collection_schema_path(space, &collection_path),
        ];
        if source_moved {
            paths = page_paths_with_order(space, paths);
            paths.push(abs_page_path(space, &old_path));
        }
        schedule_structural_paths(
            runtime.commits,
            project_path,
            space,
            StructuralChange::of(
                operation,
                StructuralOp::MakeCollection(page_history_commit_name(space, &readme_path)),
            ),
            paths,
        );
    }
    Ok(ConvertToCollectionOutcome {
        old_path,
        collection_path: collection_path.clone(),
        readme_path,
        schema_path: collection_schema_path_rel(&collection_path),
        page: converted,
    })
}

/// A folder renamed by path.
#[derive(Debug, Clone)]
pub struct RenameOutcome {
    /// The renamed folder, in the disk spelling.
    pub old_path: String,
    /// Its new path: the parent in the disk spelling, the requested name.
    pub new_path: String,
    /// Sources whose links the rename rewrote.
    pub modified_paths: Vec<String>,
}

pub async fn rename<E: GitDateExecutor>(
    space: &str,
    from: &str,
    to: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<RenameOutcome, PageError> {
    let (from, to) = super::rename_target::ensure_renamable_folder(space, from, to)?;
    let modified_paths = apply_move(space, &from, MoveTo::Rename(&to), project_path, runtime)
        .await?
        .modified_paths;
    Ok(RenameOutcome {
        old_path: from,
        new_path: to,
        modified_paths,
    })
}

/// A Page a move turned into a folder Page or back into a leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertedParent {
    pub old_path: String,
    pub new_path: String,
}

/// A source moved under a new parent.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MovePageOutcome {
    /// The moved source, in the disk spelling.
    #[serde(skip)]
    pub old_path: String,
    pub new_path: String,
    /// The leaf Page parent that became a folder Page, then the folder Page
    /// the source left that became a leaf; empty without conversions.
    pub converted_parents: Vec<ConvertedParent>,
    /// Service files removed with the directory of the folder Page that
    /// became a leaf.
    #[serde(skip)]
    pub removed_paths: Vec<PathBuf>,
}

/// Move `from` under the requested `to_parent`, resolved by the parent rule
/// of Page create. A leaf Page parent first becomes a folder Page, and the
/// folder Page the source leaves becomes a leaf when nothing else keeps it a
/// folder. The conversions and the move are one operation: one snapshot,
/// one rollback and history registered together.
pub async fn move_page<E: GitDateExecutor>(
    space: &str,
    from: &str,
    to_parent: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<MovePageOutcome, PageError> {
    ensure_path_in_space(space, from)?;
    ensure_path_in_space(space, to_parent)?;
    let from: &str = &disk_spelling(space, from);
    let plan = super::move_parent::plan_move(space, from, to_parent)?;
    apply_move(space, from, MoveTo::Parent(&plan), project_path, runtime)
        .await
        .map(|outcome| MovePageOutcome {
            old_path: from.to_string(),
            new_path: outcome.new_path,
            converted_parents: outcome.converted_parents,
            removed_paths: outcome.removed_paths,
        })
}

/// Where a structural move puts its source.
#[derive(Clone, Copy)]
enum MoveTo<'a> {
    /// A rename by path in the same parent.
    Rename(&'a str),
    /// A move under a resolved parent, with its parent conversions.
    Parent(&'a MovePlan),
}

struct MoveOutcome {
    new_path: String,
    modified_paths: Vec<String>,
    converted_parents: Vec<ConvertedParent>,
    removed_paths: Vec<PathBuf>,
}

/// Markdown sources and Collection schemas of a moved tree, which its links,
/// relations, schema defaults and unique ids may rewrite. A missing source is
/// reported by the move itself.
fn moved_tree_sources(path: &Path) -> Result<Vec<PathBuf>, PageError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files = Vec::new();
    let mut dirs = vec![path.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for child in fs::read_dir(&dir)? {
            let child = child?;
            let kind = child.file_type()?;
            let path = child.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file()
                && (path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
                    || child.file_name() == "schema.yaml")
            {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// Snapshot of every file a rename or move of `from` to `to`, or the
/// conversion of the leaf `from` into the folder Page `to`, may write, taken
/// before its first write. Returns the captured paths too.
async fn move_snapshot(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    backlinks: &BacklinkIndex,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
) -> Result<(SourceSnapshot, Vec<PathBuf>), PageError> {
    let root = Path::new(space);
    let paths =
        move_snapshot_paths(state, updates, backlinks, space, project_path, from, to).await?;
    Ok((
        SourceSnapshot::capture(&paths, Some((root.join(from), root.join(to))))?,
        paths,
    ))
}

/// Every file a relocation of `from` to `to` may write, keyed by its path
/// before the relocation: the files of its authorization plan (the
/// directories it authorizes hold no source of their own), the sidebar
/// order, the moved tree, the schemas of the destination Collections that
/// allocate unique ids and, without a Project, the relation and Space-local
/// link sources the plan does not list.
async fn move_snapshot_paths(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    backlinks: &BacklinkIndex,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
) -> Result<Vec<PathBuf>, PageError> {
    let root = Path::new(space);
    let roots = (root.join(from), root.join(to));
    let before_move = (roots.1.clone(), roots.0.clone());
    let mut paths = super::plan::move_mutation_paths_with_updates(
        state,
        space,
        project_path,
        from,
        to,
        Some(updates),
    )
    .await?
    .into_iter()
    .filter(|path| !path.is_dir())
    .collect::<Vec<_>>();
    paths.push(order_path(space));
    paths.extend(moved_tree_sources(&roots.0)?);
    for ancestor in Path::new(to).parent().into_iter().flat_map(Path::ancestors) {
        paths.push(collection_schema_path(space, &ancestor.to_string_lossy()));
    }
    if project_path.filter(|path| !path.is_empty()).is_none() {
        paths.extend(engine::relation_move_mutation_paths_with_project(
            space, None, from, to,
        )?);
        if !backlinks.is_built() {
            backlinks.build(root)?;
        }
        let mut targets = backlinks.target_paths_under(from);
        targets.push(from.to_string());
        for target in targets {
            for (source, _) in backlinks.sources_for_target(&target) {
                paths.push(root.join(source.source_path));
            }
        }
    }
    let mut paths = paths
        .iter()
        .map(|path| mapped_path(path, Some(&before_move)))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// The cause a failed conversion step returns: the operation snapshot holds
/// what the step changed, so its rollback reports what stays changed.
fn conversion_step_cause(error: PageError) -> PageError {
    match error {
        PageError::Recovery { cause, .. } => PageError::General(cause),
        error => error,
    }
}

/// Rename or move `from`, with the parent conversions of a move: every step
/// after the first write runs under one snapshot, so the operation applies
/// all its effects or restores the touched set and returns the cause.
/// History is registered once everything succeeded, only for the files that
/// actually changed, grouped by the Space that owns them, and every step
/// shares one operation identity.
async fn apply_move<E: GitDateExecutor>(
    space: &str,
    from: &str,
    to: MoveTo<'_>,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<MoveOutcome, PageError> {
    let state = runtime.index;
    let root = Path::new(space);
    let backlinks = state.backlinks_for_space_dir(root).await;
    let was_dir = root.join(from).is_dir();
    ensure_backlinks_before_structural(state, runtime.updates, project_path).await;
    revalidate_backlink_plan(state, runtime.updates, space, project_path, from, was_dir).await?;
    let (rename_to, plan, planned) = match to {
        MoveTo::Rename(to) => (Some(to), None, to),
        MoveTo::Parent(plan) => (None, Some(plan), plan.planned.as_str()),
    };
    let mut captured = move_snapshot_paths(
        state,
        runtime.updates,
        &backlinks,
        space,
        project_path,
        from,
        planned,
    )
    .await?;
    if let Some(plan) = plan {
        for (old, new) in plan.conversions() {
            captured.extend(
                move_snapshot_paths(
                    state,
                    runtime.updates,
                    &backlinks,
                    space,
                    project_path,
                    &old,
                    &new,
                )
                .await?,
            );
        }
        if let Some(folder) = plan.old_parent_dir() {
            captured.extend(store::folder_page_service_files(&root.join(folder))?);
        }
        captured.sort();
        captured.dedup();
    }
    let mut snapshot =
        SourceSnapshot::capture(&captured, Some((root.join(from), root.join(planned))))?;
    let operation = OperationId::next();
    let held = runtime.commits.map(HeldCommits::new);
    let steps = StructureRuntime {
        commits: held.as_ref().map(|held| held as &dyn StructuralCommitSink),
        ..runtime
    };
    let mut converted_parents = Vec::new();
    let mut removed_paths = Vec::new();
    let mut target_converted = false;
    let applied = async {
        if let Some(plan) = plan
            && let Some(leaf) = plan.target_leaf.as_deref()
        {
            target_converted = true;
            let folder = root.join(&plan.parent);
            let page = match convert_to_folder_with_publication(
                space,
                leaf,
                project_path,
                steps,
                true,
                operation,
            )
            .await
            {
                Ok(page) => page,
                Err(error) => {
                    // A directory that already has the name is not this move's.
                    if !matches!(&error, PageError::FileAlreadyExists(path) if *path == plan.parent)
                    {
                        snapshot.track_created(folder.join("README.md"));
                        snapshot.track_created_dir(folder);
                    }
                    return Err(conversion_step_cause(error));
                }
            };
            snapshot.track_created(root.join(&page.path));
            snapshot.track_created_dir(folder);
            converted_parents.push(ConvertedParent {
                old_path: leaf.to_string(),
                new_path: page.path,
            });
            #[cfg(test)]
            crate::page::write::checkpoint("move_parent_folder")?;
        }
        let new_path = move_sources(
            space,
            from,
            rename_to,
            plan.map(|plan| plan.parent.as_str()),
            project_path,
            steps,
            &backlinks,
            was_dir,
        )
        .await?;
        let unique_id_paths = if rename_to.is_none() {
            engine::unique_id_mutation_paths_for_item_tree(root, &new_path)?
        } else {
            Vec::new()
        };
        let changed = snapshot.changes()?;
        let rewritten = snapshot.rewritten()?;
        let left = plan.and_then(|plan| {
            Some((
                plan.old_parent.as_deref()?,
                plan.old_parent_dir()?,
                plan.old_parent_leaf()?,
            ))
        });
        if let Some((readme, folder, leaf)) = left
            && store::converts_to_leaf(root, readme)?
        {
            snapshot.track_removed_dir(root.join(folder));
            let converted =
                match convert_to_leaf_of(space, readme, project_path, steps, operation).await {
                    Ok(converted) => converted,
                    Err(error) => {
                        // A leaf that already has the name is not this move's.
                        if !matches!(&error, PageError::FileAlreadyExists(path) if *path == leaf) {
                            snapshot.track_created(root.join(&leaf));
                        }
                        return Err(conversion_step_cause(error));
                    }
                };
            snapshot.track_created(root.join(&converted.page.path));
            converted_parents.push(ConvertedParent {
                old_path: readme.to_string(),
                new_path: converted.page.path,
            });
            removed_paths = converted.removed_paths;
            #[cfg(test)]
            crate::page::write::checkpoint("move_parent_leaf")?;
        }
        Ok::<_, PageError>((new_path, unique_id_paths, changed, rewritten))
    }
    .await;
    let (new_path, unique_id_paths, changed, rewritten) = match applied {
        Ok(applied) => applied,
        Err(error) => {
            let wrote = target_converted || snapshot.relocated();
            let error = snapshot.rollback_current(error, runtime.updates).await;
            if wrote {
                republish_after_rollback(runtime, project_path, space, &captured).await;
            }
            return Err(error);
        }
    };
    if let Some(held) = held {
        held.release();
    }

    let change = StructuralChange::of(
        operation,
        if rename_to.is_some() {
            page_rename_op(space, from, &new_path)
        } else {
            StructuralOp::Move(page_commit_name(space, &new_path))
        },
    )
    .relocating(page_relocation(space, from, &new_path));
    if let Some(commits) = runtime.commits {
        for (owner, mut paths) in grouped_abs_paths_by_space(project_path, space, &changed) {
            let owner_path = owner.to_string_lossy();
            if owner != Path::new(space) {
                schedule_structural_paths(
                    Some(commits),
                    project_path,
                    &owner_path,
                    change.companion(),
                    paths,
                );
            } else if unique_id_paths.is_empty() {
                schedule_structural_paths(
                    Some(commits),
                    project_path,
                    space,
                    change.clone(),
                    paths,
                );
            } else {
                paths.extend(unique_id_paths.iter().cloned());
                paths.sort();
                paths.dedup();
                record_unique_id_changes(
                    commits,
                    project_path,
                    space,
                    paths,
                    if page_in_sensitive_collection(space, &new_path) {
                        "Move collection entry with unique_id".to_string()
                    } else {
                        format!("Move {} with unique_id", basename(&new_path))
                    },
                )
                .await;
            }
        }
    }
    let mut modified_paths = grouped_abs_paths_by_space(project_path, space, &rewritten)
        .remove(Path::new(space))
        .unwrap_or_default()
        .iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        })
        .map(|path| rel_changed_path(space, path))
        .collect::<Vec<_>>();
    modified_paths.sort();
    Ok(MoveOutcome {
        new_path,
        modified_paths,
        converted_parents,
        removed_paths,
    })
}

/// The source steps of a rename or move. Each failure is returned, so the
/// caller restores the whole touched set.
async fn move_sources<E: GitDateExecutor>(
    space: &str,
    from: &str,
    rename_to: Option<&str>,
    to_parent: Option<&str>,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
    backlinks: &BacklinkIndex,
    was_dir: bool,
) -> Result<String, PageError> {
    let state = runtime.index;
    runtime.updates.recheck_current_short_sources().await?;
    let new_path = if let Some(to) = rename_to {
        store::rename_with_project(space, from, to, project_path)?;
        to.to_string()
    } else {
        store::move_page_with_project(
            Path::new(space),
            from,
            to_parent.unwrap_or_default(),
            project_path
                .filter(|path| !path.is_empty())
                .is_none()
                .then_some(backlinks),
            project_path,
        )?
    };
    crate::storage::routes::rebase_managed_attachment_routes(
        space,
        project_path,
        from,
        &new_path,
        was_dir,
    )?;
    #[cfg(test)]
    crate::page::write::checkpoint("move_routing")?;
    if let Some(project) = project_path.filter(|path| !path.is_empty()) {
        let project = Path::new(project);
        let space_id = state.space_id_for_dir(Path::new(space)).await;
        if was_dir {
            state
                .update_links_on_folder_rename_project(
                    runtime.updates,
                    runtime.git_dates,
                    project,
                    space_id.as_deref(),
                    from,
                    &new_path,
                    None,
                )
                .await?;
        } else {
            state
                .update_links_on_rename_project(
                    runtime.updates,
                    runtime.git_dates,
                    project,
                    space_id.as_deref(),
                    from,
                    &new_path,
                    None,
                )
                .await?;
        }
        #[cfg(test)]
        crate::page::write::checkpoint("move_links")?;
        let operation_context = if rename_to.is_some() {
            "rename_page"
        } else {
            "move_page"
        };
        if was_dir {
            rebase_project_source_tree_after_move(
                runtime,
                project_path,
                space,
                space_id.as_deref(),
                from,
                &new_path,
                operation_context,
            )
            .await?;
        } else if rename_to.is_none() || !same_parent(from, &new_path) {
            rebase_project_source_after_move(
                runtime,
                project_path,
                space,
                space_id.as_deref(),
                from,
                &new_path,
                operation_context,
                true,
            )
            .await?;
        }
        if !was_dir {
            let _ = state
                .remove_file_backlinks(project, space_id.as_deref(), from)
                .await;
            let _ = state
                .update_file_backlinks(project, space_id.as_deref(), &new_path)
                .await;
        }
    } else {
        if rename_to.is_some() {
            backlinks.update_links_on_rename(Path::new(space), from, &new_path, None)?;
        }
        #[cfg(test)]
        crate::page::write::checkpoint("move_links")?;
        if was_dir {
            rebase_legacy_source_tree_after_move(space, backlinks, from, &new_path)?;
        } else if rename_to.is_none() || !same_parent(from, &new_path) {
            rebase_legacy_source_after_move(space, backlinks, from, &new_path)?;
        }
        if rename_to.is_some() {
            let _ = backlinks.update_file(Path::new(space), &new_path);
        }
    }
    #[cfg(test)]
    crate::page::write::checkpoint("move_sources")?;
    Ok(new_path)
}

/// Bring the derived projection back to the restored sources: the owning
/// Space is repaired, the restored sources of other Spaces republished.
pub(crate) async fn republish_after_rollback<E: GitDateExecutor>(
    runtime: StructureRuntime<'_, E>,
    project_path: Option<&str>,
    space: &str,
    captured: &[PathBuf],
) {
    if runtime
        .updates
        .recheck_current_short_sources()
        .await
        .is_err()
    {
        return;
    }
    update::repair_space_dir(runtime.index, runtime.updates, runtime.git_dates, space).await;
    let others = grouped_abs_paths_by_space(project_path, space, captured)
        .into_iter()
        .filter(|(owner, _)| owner != Path::new(space))
        .flat_map(|(_, paths)| paths)
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        })
        .collect::<Vec<_>>();
    if !others.is_empty() {
        update::publish_paths_or_repair(
            runtime.index,
            runtime.updates,
            runtime.git_dates,
            project_path,
            space,
            others,
            "structural_rollback",
        )
        .await;
    }
}

pub async fn duplicate<E: GitDateExecutor>(
    space: &str,
    file_path: &str,
    project_path: Option<&str>,
    runtime: StructureRuntime<'_, E>,
) -> Result<Page, PageError> {
    ensure_path_in_space(space, file_path)?;
    let file_path: &str = &disk_spelling(space, file_path);
    let old_name = page_history_commit_name(space, file_path);
    runtime.updates.recheck_current_short_sources().await?;
    let duplicated = store::duplicate_page(Path::new(space), file_path)?;
    let root_path = duplicated
        .path
        .rsplit_once('/')
        .filter(|(_, name)| name.eq_ignore_ascii_case("README.md"))
        .map(|(parent, _)| parent)
        .unwrap_or(&duplicated.path);
    update::publish_tree_or_repair(
        runtime.index,
        runtime.updates,
        runtime.git_dates,
        project_path,
        space,
        root_path,
        "duplicate_page",
    )
    .await;
    if let Some(commits) = runtime.commits {
        let mut paths = page_paths_with_order(space, [abs_page_path(space, root_path)]);
        let unique_id_paths =
            engine::unique_id_mutation_paths_for_item_tree(Path::new(space), &duplicated.path)?;
        if unique_id_paths.is_empty() {
            schedule_structural_paths(
                Some(commits),
                project_path,
                space,
                StructuralChange::new(StructuralOp::Duplicate {
                    old: old_name,
                    new: page_history_commit_name(space, &duplicated.path),
                })
                .creating(page_entity(space, root_path)),
                paths,
            );
        } else {
            paths.extend(unique_id_paths);
            record_unique_id_changes(
                commits,
                project_path,
                space,
                paths,
                if page_in_sensitive_collection(space, file_path)
                    || page_in_sensitive_collection(space, &duplicated.path)
                {
                    "Duplicate collection entry".to_string()
                } else {
                    format!(
                        "Duplicate {old_name} → {}",
                        page_history_name(&duplicated.path)
                    )
                },
            )
            .await;
        }
    }
    Ok(duplicated)
}

/// Hands an operation's changed set together with the `unique_id` values and
/// the schema `next` it allocated to the content commit rules: like any
/// content change they stay pending until a manual commit, or an automatic
/// content version when content commits are enabled. There is no separate
/// immediate commit.
async fn record_unique_id_changes(
    commits: &dyn StructuralCommitSink,
    project_path: Option<&str>,
    space: &str,
    paths: Vec<PathBuf>,
    message: String,
) {
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        return;
    };
    commits
        .commit_now(Path::new(project), Path::new(space), paths, message)
        .await;
}
