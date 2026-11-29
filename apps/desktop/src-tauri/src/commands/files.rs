use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::actors::ActorCandidate;
use crate::commands::blocking;
use crate::error::AppError;
use crate::git::access::{
    require_repository_mutation, require_repository_mutation_paths, scope_authorized_mutation_paths,
};
use crate::git::{GitState, require_cli};
use crate::index::{IndexState, update::IndexUpdateState};
use crate::properties::read;
use svode_core::collections::engine::{
    self as engine, CollectionInfo, CollectionSchema, Column, Filter, PropertyOption, PropertyType,
    RelationBacklink, RelationTwoWayDiagnostics, ResolvedRelation, Sort, View,
};
use svode_core::git::autocommit::{AutocommitService, StructuralChange, StructuralOp};
use svode_core::page::store::{self, Page};
use svode_core::page::templates::{self, TemplateInfo, TemplateKind};

pub(crate) mod collections;
mod schema;

pub(crate) use svode_runtime::pages::structural::{
    abs_page_path, maybe_autocommit_structural_paths, page_entity, page_history_name,
    page_in_sensitive_collection, page_paths_with_order, root_path_for_head,
};

fn property_type_message(type_: PropertyType) -> &'static str {
    match type_ {
        PropertyType::Text => "text",
        PropertyType::Number => "number",
        PropertyType::UniqueId => "unique_id",
        PropertyType::Select => "select",
        PropertyType::MultiSelect => "multi_select",
        PropertyType::Status => "status",
        PropertyType::Date => "date",
        PropertyType::Relation => "relation",
        PropertyType::Actor => "actor",
        PropertyType::Boolean => "boolean",
        PropertyType::Url => "url",
        PropertyType::Email => "email",
        PropertyType::Phone => "phone",
        // Input never names it; see `PropertyType::Newer`.
        PropertyType::Newer => "newer",
    }
}

fn schema_commit_message(
    schema: &CollectionSchema,
    default: impl Into<String>,
    sensitive: &'static str,
) -> String {
    schema_commit_message_with_previous(schema, false, default, sensitive)
}

fn schema_commit_message_with_previous(
    schema: &CollectionSchema,
    was_sensitive: bool,
    default: impl Into<String>,
    sensitive: &'static str,
) -> String {
    if was_sensitive || engine::schema_has_sensitive_columns(schema) {
        sensitive.to_string()
    } else {
        default.into()
    }
}

fn collection_has_sensitive_columns(space: &str, collection_path: &str) -> bool {
    engine::read_collection_schema(space, collection_path)
        .map(|schema| engine::schema_has_sensitive_columns(&schema))
        .unwrap_or(false)
}

fn template_name_for_commit(space: &str, collection_path: &str, name: String) -> String {
    if collection_has_sensitive_columns(space, collection_path) {
        "collection template".to_string()
    } else {
        name
    }
}

fn json_to_yaml_value(value: serde_json::Value) -> Result<serde_norway::Value, AppError> {
    serde_norway::to_value(value)
        .map_err(|e| AppError::General(format!("could not convert JSON to YAML value: {e}")))
}

async fn maybe_autocommit_schema(
    autocommit: &AutocommitService,
    project_path: Option<&str>,
    space: &str,
    paths: Vec<PathBuf>,
    message: String,
) {
    let Some(project_path) = project_path.filter(|path| !path.is_empty()) else {
        return;
    };
    if let Err(e) = autocommit
        .commit_paths_now(
            PathBuf::from(project_path),
            PathBuf::from(space),
            paths,
            message,
        )
        .await
    {
        tracing::warn!("schema autocommit failed: {e}");
    }
}

async fn require_planned_mutation_paths(
    app: &AppHandle,
    space: &str,
    mut paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, AppError> {
    paths.push(PathBuf::from(space));
    require_repository_mutation_paths(app, paths.clone()).await?;
    Ok(paths)
}

async fn apply_collection_mutation<T>(
    app: &AppHandle,
    space: &str,
    mutation: engine::PreparedCollectionMutation<T>,
) -> Result<engine::CollectionMutationOutcome<T>, AppError>
where
    T: Send + 'static,
{
    let authorized_paths =
        require_planned_mutation_paths(app, space, mutation.paths().to_vec()).await?;
    scope_authorized_mutation_paths(authorized_paths, async move {
        mutation.apply().map_err(AppError::from)
    })
    .await
}

#[cfg(test)]
mod tests;
