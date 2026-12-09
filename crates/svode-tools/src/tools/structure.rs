//! Structural content actions through the shared core workflows: delete,
//! rename, move, reorder, shape conversions and Collection create.
//!
//! Every action authorizes the planned touched-set of its core plan before
//! the first write and runs without a commit sink.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::json;
use svode_core::collections::engine::{self, CollectionSchema, Column, View};
use svode_core::git::cli::GitCli;
use svode_core::page::PageError;
use svode_core::page::identity::ContentOwnerKind;
use svode_core::page::metadata::relative_changed_paths;
use svode_core::page::store::Cover;
use svode_core::structure::{self, CollectionCreate, ConvertToCollectionOutcome, StructureRuntime};

use crate::args::{CollectionArgs, PathArgs};
use crate::error::ToolError;
use crate::host::{ContentRelocation, RequestTarget, ToolHost};
use crate::mutation::{PageHandles, authorize, failure, space_relative_busy, within_authorized};
use crate::owner::{
    collection_readme_path, require_collection_item, require_owner, require_standalone_page,
};
use crate::path::{ensure_inside, validate_markdown_path, validate_public_rel_path};
use crate::result::ToolCallResult;
use crate::target::{is_root_space_id, physical_project, resolve_space};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RenameContentArgs {
    #[serde(default)]
    space_id: Option<String>,
    from: String,
    to: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MoveContentArgs {
    #[serde(default)]
    space_id: Option<String>,
    from: String,
    to_parent: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReorderContentArgs {
    #[serde(default)]
    space_id: Option<String>,
    parent_path: String,
    ordered_children: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReorderSpacesArgs {
    ordered_space_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateCollectionArgs {
    #[serde(default)]
    space_id: Option<String>,
    parent_path: String,
    title: String,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    cover: Option<Cover>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    columns: Option<Vec<Column>>,
    #[serde(default)]
    views: Option<Vec<View>>,
}

/// Core structure runtime over the host mutation runtime, without history.
pub(super) fn structure_runtime<'a>(handles: &'a PageHandles<'a>) -> StructureRuntime<'a, GitCli> {
    StructureRuntime {
        index: handles.runtime.index,
        updates: handles.runtime.updates,
        git_dates: handles.git_dates(),
        commits: None,
    }
}

pub(crate) async fn create_collection(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: CreateCollectionArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let parent_path = validate_public_rel_path(&args.parent_path, true)?;
    ensure_inside(Path::new(&space), &parent_path)?;
    let schema = schema_for_create_collection(args.columns, args.views);
    let handles = PageHandles::of(host);
    let outcome = match Box::pin(structure::create_collection(
        CollectionCreate {
            space: space.clone(),
            parent_path: (!parent_path.is_empty()).then_some(parent_path),
            title: args.title,
            body: args.body,
            icon: args.icon,
            description: args.description,
            cover: args.cover,
            schema,
            allocate_unique_title: false,
            project: Some(physical_project(host, target)?),
        },
        structure_runtime(&handles),
        |paths| authorize(host, &space, paths),
    ))
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return failure(error).map_err(|error| space_relative_busy(&space, error)),
    };
    let changed_paths = relative_changed_paths(&space, &outcome.changed_paths);
    let warnings = outcome.collection.warnings.clone();
    Ok(ToolCallResult::ok(
        format!("Created collection {}.", outcome.collection_path),
        json!({
            "collectionPath": outcome.collection_path,
            "collection": outcome.collection,
            "schema": outcome.schema,
            "changedPaths": changed_paths,
            "warnings": warnings
        }),
    ))
}

/// Initial schema of a created Collection: explicit columns replace the
/// defaults and, without explicit views, become the default table fields.
fn schema_for_create_collection(
    columns: Option<Vec<Column>>,
    views: Option<Vec<View>>,
) -> CollectionSchema {
    let mut schema = engine::default_collection_schema();
    if let Some(columns) = columns {
        let fields = std::iter::once("title".to_string())
            .chain(columns.iter().map(|column| column.name.clone()))
            .collect::<Vec<_>>();
        schema.columns = columns;
        if views.is_none()
            && let Some(View::Table { visible_fields, .. }) = schema.views.first_mut()
        {
            *visible_fields = fields;
        }
    }
    if let Some(views) = views {
        schema.views = views;
    }
    schema
}

pub(crate) async fn convert_to_collection(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: PathArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let path = validate_public_rel_path(&args.path, false)?;
    ensure_inside(Path::new(&space), &path)?;
    let handles = PageHandles::of(host);
    let physical = physical_project(host, target)?;
    let project = physical.as_str();
    let source = Path::new(&space).join(&path);
    let moves_leaf = source.is_file()
        && !source
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("README.md"));
    let planned = if moves_leaf {
        structure::plan::backlink_mutation_paths_with_updates(
            handles.runtime.index,
            &space,
            Some(project),
            &path,
            false,
            Some(handles.runtime.updates),
        )
        .await?
    } else {
        Vec::new()
    };
    let authorized = authorize(host, &space, planned).await?;
    let (conversion, changes) = within_authorized(
        host,
        authorized,
        observe_structural_change(&space, &target.project_path, async {
            Box::pin(structure::convert_to_collection(
                &space,
                &path,
                Some(project),
                structure_runtime(&handles),
            ))
            .await
            .map_err(collection_conversion_error)
        }),
    )
    .await
    .map_err(|error| space_relative_busy(&space, error))?;
    Ok(collection_conversion_result(conversion, changes))
}

pub(crate) async fn delete_page(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: PathArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let path = validate_markdown_path(&args.path)?;
    ensure_inside(Path::new(&space), &path)?;
    require_standalone_page(&space, &path)?;
    delete_markdown_content(host, target, &space, path, "Page").await
}

pub(crate) async fn delete_collection_item(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: PathArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let path = validate_markdown_path(&args.path)?;
    ensure_inside(Path::new(&space), &path)?;
    require_collection_item(&space, &path)?;
    delete_markdown_content(host, target, &space, path, "Collection item").await
}

pub(crate) async fn delete_collection(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: CollectionArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let collection_path = validate_public_rel_path(&args.collection_path, true)?;
    let path = collection_readme_path(&collection_path);
    ensure_inside(Path::new(&space), &path)?;
    require_owner(&space, &path, ContentOwnerKind::Collection)?;
    delete_markdown_content(host, target, &space, path, "Collection").await
}

/// Deletes a page with its relation cleanup; the touched-set includes every
/// source whose relations reference a deleted page.
async fn delete_markdown_content(
    host: &impl ToolHost,
    target: &RequestTarget,
    space: &str,
    path: String,
    label: &str,
) -> Result<ToolCallResult, ToolError> {
    let physical = physical_project(host, target)?;
    let project = physical.as_str();
    let planned = structure::delete_mutation_paths(space, Some(project), &path)?;
    let authorized = authorize(host, space, planned).await?;
    let handles = PageHandles::of(host);
    let deleted = within_authorized(host, authorized, async {
        Ok(Box::pin(structure::delete(
            space,
            &path,
            Some(project),
            structure_runtime(&handles),
        ))
        .await?)
    })
    .await
    .map_err(|error| space_relative_busy(space, error))?;
    Ok(ToolCallResult::ok(
        format!("Deleted {label} {}.", deleted.source_path),
        json!({
            "deletedRoot": deleted.deleted_root,
            "deletedPaths": deleted.deleted_paths,
            "cascadeTouched": deleted.cascade_touched,
            "changedPaths": deleted.changed_paths
        }),
    ))
}

pub(crate) async fn rename_content(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: RenameContentArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let from = validate_public_rel_path(&args.from, false)?;
    let to = validate_public_rel_path(&args.to, false)?;
    ensure_inside(Path::new(&space), &from)?;
    ensure_inside(Path::new(&space), &to)?;
    let physical = physical_project(host, target)?;
    let project = physical.as_str();
    let handles = PageHandles::of(host);
    let planned = structure::plan::rename_mutation_paths_with_updates(
        handles.runtime.index,
        &space,
        Some(project),
        &from,
        &to,
        Some(handles.runtime.updates),
    )
    .await?;
    let authorized = authorize(host, &space, planned).await?;
    let (renamed, changes) = within_authorized(
        host,
        authorized,
        observe_structural_change(&space, &target.project_path, async {
            Ok(Box::pin(structure::rename(
                &space,
                &from,
                &to,
                Some(project),
                structure_runtime(&handles),
            ))
            .await?)
        }),
    )
    .await
    .map_err(|error| space_relative_busy(&space, error))?;
    Ok(structural_operation_result(
        "Renamed content",
        &renamed.old_path,
        &renamed.new_path,
        changes,
    ))
}

pub(crate) async fn move_content(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: MoveContentArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let from = validate_public_rel_path(&args.from, false)?;
    let to_parent = validate_public_rel_path(&args.to_parent, true)?;
    ensure_inside(Path::new(&space), &from)?;
    ensure_inside(Path::new(&space), &to_parent)?;
    let physical = physical_project(host, target)?;
    let project = physical.as_str();
    let handles = PageHandles::of(host);
    let planned = structure::plan::move_page_mutation_paths_with_updates(
        handles.runtime.index,
        &space,
        Some(project),
        &from,
        &to_parent,
        Some(handles.runtime.updates),
    )
    .await?;
    let authorized = authorize(host, &space, planned).await?;
    // A Desktop keeps the content it shows at a path the move leaves and takes
    // it to the new path once the move ends.
    host.content_relocating(Path::new(&space));
    let outcome = within_authorized(
        host,
        authorized,
        observe_structural_change(&space, &target.project_path, async {
            Ok(Box::pin(structure::move_page(
                &space,
                &from,
                &to_parent,
                Some(project),
                structure_runtime(&handles),
            ))
            .await?)
        }),
    )
    .await;
    host.content_relocated(
        Path::new(&space),
        &outcome
            .as_ref()
            .map(|(moved, _)| move_relocations(moved))
            .unwrap_or_default(),
    );
    let (moved, mut changes) = outcome.map_err(|error| space_relative_busy(&space, error))?;
    changes.include(&space, &target.project_path, &moved.removed_paths);
    let mut result =
        structural_operation_result("Moved content", &moved.old_path, &moved.new_path, changes);
    if let Some(structured_content) = result.structured_content.as_mut() {
        structured_content["convertedParents"] = json!(moved.converted_parents);
    }
    Ok(result)
}

/// The paths a move left: a converted target before the moved content, a
/// folder Page that became a leaf after it.
fn move_relocations(moved: &structure::MovePageOutcome) -> Vec<ContentRelocation> {
    let converted = |parent: &structure::ConvertedParent| ContentRelocation {
        from: parent.old_path.clone(),
        to: parent.new_path.clone(),
        converted: true,
    };
    let became_folder = |parent: &&structure::ConvertedParent| {
        Path::new(&parent.new_path)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("README.md"))
    };
    let (targets, emptied): (Vec<_>, Vec<_>) =
        moved.converted_parents.iter().partition(became_folder);
    targets
        .into_iter()
        .map(converted)
        .chain(std::iter::once(ContentRelocation {
            from: moved.old_path.clone(),
            to: moved.new_path.clone(),
            converted: false,
        }))
        .chain(emptied.into_iter().map(converted))
        .collect()
}

pub(crate) async fn reorder_content(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: ReorderContentArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let parent_path = validate_public_rel_path(&args.parent_path, true)?;
    ensure_inside(Path::new(&space), &parent_path)?;
    let authorized = authorize(
        host,
        &space,
        vec![Path::new(&space).join(".svode/order.json")],
    )
    .await?;
    let result = within_authorized(host, authorized, async {
        Ok(svode_core::content_tree::reorder_content(
            &space,
            &parent_path,
            args.ordered_children,
        )?)
    })
    .await
    .map_err(|error| space_relative_busy(&space, error))?;
    let changed_paths = if result.changed {
        vec![".svode/order.json"]
    } else {
        Vec::new()
    };
    Ok(ToolCallResult::ok(
        format!("Reordered {} direct children.", result.previous_order.len()),
        json!({
            "parentPath": result.parent_path,
            "previousOrder": result.previous_order,
            "orderedChildren": result.ordered_children,
            "changedPaths": changed_paths,
        }),
    ))
}

pub(crate) async fn reorder_spaces(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: ReorderSpacesArgs,
) -> Result<ToolCallResult, ToolError> {
    if args.ordered_space_ids.iter().any(|id| is_root_space_id(id)) {
        return Err(ToolError::new(
            "INVALID_SPACE_ORDER",
            "the root space is pinned and must not be included",
        ));
    }
    let authorized = authorize(
        host,
        &target.project_path,
        vec![Path::new(&target.project_path).join(".svode/config.json")],
    )
    .await?;
    let outcome = within_authorized(host, authorized, async {
        Ok(structure::reorder_child_spaces(
            Path::new(&target.project_path),
            args.ordered_space_ids,
        )?)
    })
    .await
    .map_err(|error| space_relative_busy(&target.project_path, error))?;
    let changed_paths = if outcome.changed {
        vec![".svode/config.json"]
    } else {
        Vec::new()
    };
    Ok(ToolCallResult::ok(
        format!(
            "Reordered {} child spaces.",
            outcome.ordered_space_ids.len()
        ),
        json!({
            "previousOrder": outcome.previous_order,
            "orderedSpaceIds": outcome.ordered_space_ids,
            "changedPaths": changed_paths,
        }),
    ))
}

pub(crate) async fn convert_page_to_leaf(
    host: &impl ToolHost,
    target: &RequestTarget,
    args: PathArgs,
) -> Result<ToolCallResult, ToolError> {
    let space = resolve_space(target, args.space_id.as_deref())?;
    let path = validate_markdown_path(&args.path)?;
    ensure_inside(Path::new(&space), &path)?;
    require_standalone_page(&space, &path)?;
    let physical = physical_project(host, target)?;
    let project = physical.as_str();
    let handles = PageHandles::of(host);
    let planned = structure::plan::backlink_mutation_paths_with_updates(
        handles.runtime.index,
        &space,
        Some(project),
        &path,
        false,
        Some(handles.runtime.updates),
    )
    .await?;
    let authorized = authorize(host, &space, planned).await?;
    let (converted, mut changes) = within_authorized(
        host,
        authorized,
        observe_structural_change(&space, &target.project_path, async {
            Ok(Box::pin(structure::convert_to_leaf(
                &space,
                &path,
                Some(project),
                structure_runtime(&handles),
            ))
            .await?)
        }),
    )
    .await
    .map_err(|error| space_relative_busy(&space, error))?;
    changes.include(&space, &target.project_path, &converted.removed_paths);
    let page = converted.page;
    let mut result = structural_operation_result(
        "Converted directory-backed Page to leaf Page",
        &converted.old_path,
        &page.path,
        changes,
    );
    if let Some(structured_content) = result.structured_content.as_mut() {
        structured_content["page"] = json!(page);
    }
    Ok(result)
}

/// Source paths a structural action changed, relative to its Space and to
/// its Project.
struct StructuralChanges {
    space: Vec<String>,
    project: Vec<String>,
}

impl StructuralChanges {
    /// Adds files the action changed that are not structural sources, such as
    /// the service files removed with a folder Page.
    fn include(&mut self, space: &str, project: &str, paths: &[PathBuf]) {
        for (changed, root) in [(&mut self.space, space), (&mut self.project, project)] {
            changed.extend(relative_changed_paths(root, paths));
            changed.sort();
            changed.dedup();
        }
    }
}

/// Runs a structural action and reports the structural sources whose content
/// differs afterwards: Markdown, schemas, order files and the Space root Git
/// attribute files.
async fn observe_structural_change<T>(
    space: &str,
    project: &str,
    operation: impl Future<Output = Result<T, ToolError>>,
) -> Result<(T, StructuralChanges), ToolError> {
    let before = snapshot_structural_paths(Path::new(space))?;
    let before_project = snapshot_structural_paths(Path::new(project))?;
    let value = operation.await?;
    let changes = StructuralChanges {
        space: changed_structural_paths(before, Path::new(space))?,
        project: changed_structural_paths(before_project, Path::new(project))?,
    };
    Ok((value, changes))
}

struct TouchedPaths {
    backlinks: Vec<String>,
    relations: Vec<String>,
    order: Vec<String>,
}

fn touched_paths(affected_project_paths: &[String]) -> TouchedPaths {
    let select = |keep: fn(&str) -> bool| {
        affected_project_paths
            .iter()
            .filter(|path| keep(path))
            .cloned()
            .collect::<Vec<_>>()
    };
    TouchedPaths {
        backlinks: select(|path| path.ends_with(".md")),
        relations: select(|path| path.ends_with(".md") || path.ends_with("schema.yaml")),
        order: select(|path| path.ends_with(".svode/order.json")),
    }
}

fn structural_operation_result(
    action: &str,
    old_path: &str,
    new_path: &str,
    changes: StructuralChanges,
) -> ToolCallResult {
    let touched = touched_paths(&changes.project);
    ToolCallResult::ok(
        format!("{action}: {old_path} → {new_path}."),
        json!({
            "oldPath": old_path,
            "newPath": new_path,
            "changedPaths": changes.space,
            "affectedProjectPaths": changes.project,
            "touchedPaths": {
                "backlinks": touched.backlinks,
                "relations": touched.relations,
                "order": touched.order,
                "index": [old_path, new_path],
            },
        }),
    )
}

fn collection_conversion_result(
    conversion: ConvertToCollectionOutcome,
    changes: StructuralChanges,
) -> ToolCallResult {
    let touched = touched_paths(&changes.project);
    let old_path = conversion.old_path;
    let collection_path = conversion.collection_path;
    let readme_path = conversion.readme_path;
    let index_paths = vec![old_path.clone(), readme_path.clone()];
    let warnings = conversion.page.warnings.clone();

    ToolCallResult::ok(
        format!("Converted {} to collection {}.", old_path, collection_path),
        json!({
            "oldPath": old_path,
            "collectionPath": collection_path,
            "readmePath": readme_path,
            "schemaPath": conversion.schema_path,
            "collection": conversion.page,
            "changedPaths": changes.space,
            "affectedProjectPaths": changes.project,
            "touchedPaths": {
                "backlinks": touched.backlinks,
                "relations": touched.relations,
                "order": touched.order,
                "index": index_paths,
            },
            "warnings": warnings,
        }),
    )
}

/// Conversion rule violations keep their own stable code in the public
/// Page vocabulary.
fn collection_conversion_error(error: PageError) -> ToolError {
    match error {
        PageError::General(message) => ToolError::new(
            "INVALID_COLLECTION_CONVERSION",
            message
                .replace("folder document", "directory-backed Page")
                .replace("document", "Page"),
        ),
        other => other.into(),
    }
}

fn snapshot_structural_paths(root: &Path) -> Result<HashMap<String, u64>, ToolError> {
    let mut snapshot = HashMap::new();
    snapshot_structural_paths_inner(root, root, &mut snapshot)?;
    Ok(snapshot)
}

fn snapshot_structural_paths_inner(
    root: &Path,
    directory: &Path,
    snapshot: &mut HashMap<String, u64>,
) -> Result<(), ToolError> {
    for item in fs::read_dir(directory)? {
        let item = item?;
        let path = item.path();
        let file_name = item.file_name();
        let file_name = file_name.to_string_lossy();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if file_name == ".git" || file_name == "node_modules" {
                continue;
            }
            snapshot_structural_paths_inner(root, &path, snapshot)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let is_relevant = path.extension().is_some_and(|extension| extension == "md")
            || file_name == "schema.yaml"
            || (directory == root && matches!(file_name.as_ref(), ".gitignore" | ".gitattributes"))
            || (file_name == "order.json"
                && path
                    .parent()
                    .is_some_and(|parent| parent.file_name().is_some_and(|name| name == ".svode")));
        if !is_relevant {
            continue;
        }
        let content = fs::read(&path)?;
        let hash = content.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        let rel = path
            .strip_prefix(root)
            .map(PathBuf::from)
            .unwrap_or(path.clone())
            .to_string_lossy()
            .replace('\\', "/");
        snapshot.insert(rel, hash);
    }
    Ok(())
}

fn changed_structural_paths(
    before: HashMap<String, u64>,
    root: &Path,
) -> Result<Vec<String>, ToolError> {
    let after = snapshot_structural_paths(root)?;
    let mut paths = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::decode;

    #[test]
    fn create_collection_rejects_removed_document_label_argument() {
        let args = json!({
            "parentPath": "",
            "title": "Tasks",
            "documentLabel": "Documents"
        });
        assert!(decode::<CreateCollectionArgs>(args).is_err());
    }

    #[test]
    fn collection_conversion_maps_validation_errors_to_stable_code() {
        let error = collection_conversion_error(PageError::General(
            "document is already a collection".to_string(),
        ));

        assert_eq!(error.code, "INVALID_COLLECTION_CONVERSION");
        assert_eq!(error.message, "Page is already a collection");
    }
}
