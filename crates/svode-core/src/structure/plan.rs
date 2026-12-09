//! Touched-set planners. Each returns every path the matching operation may
//! write, so the caller authorizes the whole set before the first change.

use std::path::{Path, PathBuf};

use crate::collections::engine::{self, CollectionSchema};
use crate::index::{state::IndexRuntimeState, update::IndexUpdateState};
use crate::page::store;
use crate::page::{PageError, disk_spelling, ensure_path_in_space};
use crate::storage::routes::{
    managed_attachment_local_rules_path, managed_attachment_policy_paths,
};

pub async fn move_mutation_paths(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
) -> Result<Vec<PathBuf>, PageError> {
    move_mutation_paths_with_updates(state, space, project_path, from, to, None).await
}

pub async fn move_mutation_paths_with_updates(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
    updates: Option<&IndexUpdateState<'_>>,
) -> Result<Vec<PathBuf>, PageError> {
    ensure_path_in_space(space, from)?;
    ensure_path_in_space(space, to)?;
    let from: &str = &disk_spelling(space, from);
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        let mut paths = vec![PathBuf::from(space)];
        paths.extend(managed_attachment_policy_paths(space, None));
        return Ok(paths);
    };
    let mut paths =
        engine::relation_move_mutation_paths_with_project(space, Some(project), from, to)?;
    let space_id = state.space_id_for_dir(Path::new(space)).await;
    let link_plan = if Path::new(space).join(from).is_dir() {
        state
            .plan_links_on_folder_rename_project_with_updates(
                Path::new(project),
                space_id.as_deref(),
                from,
                updates,
            )
            .await?
    } else {
        state
            .plan_links_on_rename_project_with_updates(
                Path::new(project),
                space_id.as_deref(),
                from,
                updates,
            )
            .await?
    };
    paths.extend_from_slice(link_plan.mutation_paths());
    paths.extend(managed_attachment_policy_paths(space, Some(project)));
    paths.push(PathBuf::from(space));
    paths.extend(crate::git::ops::submodule_parent(Some(project), space).await?);
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Touched set of a move of `from` under the requested `to_parent`: the move
/// itself and the conversions of a leaf Page parent and of the folder Page
/// the source leaves. A parent the move refuses is refused before planning.
pub async fn move_page_mutation_paths(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to_parent: &str,
) -> Result<Vec<PathBuf>, PageError> {
    move_page_mutation_paths_with_updates(state, space, project_path, from, to_parent, None).await
}

pub async fn move_page_mutation_paths_with_updates(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to_parent: &str,
    updates: Option<&IndexUpdateState<'_>>,
) -> Result<Vec<PathBuf>, PageError> {
    ensure_path_in_space(space, from)?;
    ensure_path_in_space(space, to_parent)?;
    let from: &str = &disk_spelling(space, from);
    let plan = super::move_parent::plan_move(space, from, to_parent)?;
    let mut paths =
        move_mutation_paths_with_updates(state, space, project_path, from, &plan.planned, updates)
            .await?;
    for (old, new) in plan.conversions() {
        paths.extend(
            move_mutation_paths_with_updates(state, space, project_path, &old, &new, updates)
                .await?,
        );
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Touched set of a rename by path, planned only for a folder without a
/// title: any other target is refused before planning.
pub async fn rename_mutation_paths(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
) -> Result<Vec<PathBuf>, PageError> {
    rename_mutation_paths_with_updates(state, space, project_path, from, to, None).await
}

pub async fn rename_mutation_paths_with_updates(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
    updates: Option<&IndexUpdateState<'_>>,
) -> Result<Vec<PathBuf>, PageError> {
    let (from, to) = super::rename_target::ensure_renamable_folder(space, from, to)?;
    move_mutation_paths_with_updates(state, space, project_path, &from, &to, updates).await
}

pub async fn backlink_mutation_paths(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    folder_rename: bool,
) -> Result<Vec<PathBuf>, PageError> {
    backlink_mutation_paths_with_updates(state, space, project_path, from, folder_rename, None)
        .await
}

pub async fn backlink_mutation_paths_with_updates(
    state: &IndexRuntimeState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    folder_rename: bool,
    updates: Option<&IndexUpdateState<'_>>,
) -> Result<Vec<PathBuf>, PageError> {
    ensure_path_in_space(space, from)?;
    let from: &str = &disk_spelling(space, from);
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        return Ok(vec![PathBuf::from(space)]);
    };
    let space_id = state.space_id_for_dir(Path::new(space)).await;
    let plan = if folder_rename {
        state
            .plan_links_on_folder_rename_project_with_updates(
                Path::new(project),
                space_id.as_deref(),
                from,
                updates,
            )
            .await?
    } else {
        state
            .plan_links_on_rename_project_with_updates(
                Path::new(project),
                space_id.as_deref(),
                from,
                updates,
            )
            .await?
    };
    let mut paths = plan.mutation_paths().to_vec();
    paths.push(PathBuf::from(space));
    Ok(paths)
}

/// Re-plan the backlink touched-set and confirm it is still covered by the
/// authorization taken before the operation started.
pub(crate) async fn revalidate_backlink_plan(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    folder_rename: bool,
) -> Result<(), PageError> {
    let paths = backlink_mutation_paths_with_updates(
        state,
        space,
        project_path,
        from,
        folder_rename,
        Some(updates),
    )
    .await?;
    Ok(crate::git::access::ensure_mutation_paths_were_authorized(
        &paths,
    )?)
}

pub fn delete_mutation_paths(
    space: &str,
    project_path: Option<&str>,
    path: &str,
) -> Result<Vec<PathBuf>, PageError> {
    ensure_path_in_space(space, path)?;
    let path: &str = &disk_spelling(space, path);
    let deleted = store::planned_deleted_page_paths(space, path)?;
    let mut paths = engine::cascade_clean_deleted_items_mutation_paths_with_project(
        space,
        project_path.filter(|path| !path.is_empty()),
        &deleted,
    )?;
    paths.push(managed_attachment_local_rules_path(space, project_path));
    paths.push(PathBuf::from(space));
    paths.sort();
    paths.dedup();
    Ok(paths)
}

pub fn collection_create_schema_paths(
    space: &str,
    parent_path: Option<&str>,
    title: &str,
    schema: CollectionSchema,
    allocate_unique_title: bool,
    project_path: Option<&str>,
) -> Result<Vec<PathBuf>, PageError> {
    ensure_path_in_space(space, parent_path.unwrap_or_default())?;
    let (parent, _) = super::ops::resolved_create_parent(space, parent_path)?;
    let planned =
        store::planned_collection_source(space, parent.as_deref(), title, allocate_unique_title)?;
    let collection_path = planned
        .path
        .strip_suffix(".md")
        .ok_or_else(|| PageError::General("Collection Page must be Markdown".into()))?;
    Ok(
        engine::prepare_initial_collection_schema(space, collection_path, schema, project_path)?
            .paths()
            .to_vec(),
    )
}
