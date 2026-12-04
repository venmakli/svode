//! Collection operations shared by embedded and headless placements.
use super::{
    ChangeSchemaTypeResult, CollectionItemRead, CollectionOperations, SchemaOperations, read,
};
use crate::error::AppError;
use crate::pages::operations_host::PageHost;
use crate::pages::structural::{
    abs_page_path, maybe_autocommit_structural_paths, page_entity, page_history_name,
    page_in_sensitive_collection, page_paths_with_order, root_path_for_head,
};
use crate::watcher::WatchHost;
use std::path::{Path, PathBuf};
use svode_core::collections::engine::{
    self as engine, CollectionInfo, CollectionSchema, Column, Filter, PropertyOption, PropertyType,
    RelationBacklink, RelationTwoWayDiagnostics, ResolvedRelation, Sort, View,
};
use svode_core::git::autocommit::{AutocommitService, StructuralChange, StructuralOp};
use svode_core::page::store::{self, Page};
use svode_core::page::templates::{self, TemplateInfo, TemplateKind};
async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Background task failed: {error}")))?
}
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
    host: &impl PageHost,
    space: &str,
    mut paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, AppError> {
    svode_core::git::version_context::admit_mutation_paths(&paths).await?;
    paths.push(PathBuf::from(space));
    crate::git::access::require_each_repository(paths.clone(), |repository| async move {
        host.authorize_mutation(&repository).await
    })
    .await?;
    Ok(paths)
}

async fn apply_collection_mutation<T>(
    host: &impl PageHost,
    space: &str,
    mutation: engine::PreparedCollectionMutation<T>,
) -> Result<engine::CollectionMutationOutcome<T>, AppError>
where
    T: Send + 'static,
{
    let authorized_paths =
        require_planned_mutation_paths(host, space, mutation.paths().to_vec()).await?;
    svode_core::git::access::scope_authorized_mutation_paths(
        authorized_paths,
        async move { mutation.apply().map_err(AppError::from) },
        AppError::from,
    )
    .await
}

impl<T: PageHost> CollectionOperations for T {
    async fn list_templates(
        &self,
        space: String,
        collection_path: String,
    ) -> Result<Vec<TemplateInfo>, AppError> {
        blocking(move || Ok(templates::list(&space, &collection_path)?)).await
    }

    async fn create_template(
        &self,
        space: String,
        collection_path: String,
        title: String,
        kind: TemplateKind,
        project_path: Option<String>,
    ) -> Result<String, AppError> {
        let autocommit = self.page_autocommit();
        let paths = templates::create_mutation_paths(&space, &collection_path, &title, kind, None)?;
        let authorized = require_planned_mutation_paths(self, &space, paths).await?;
        let path = svode_core::git::access::scope_authorized_mutation_paths(
            authorized,
            async {
                templates::create(&space, &collection_path, &title, kind, None)
                    .map(|created| created.head_path)
                    .map_err(AppError::from)
            },
            AppError::from,
        )
        .await?;
        let root = root_path_for_head(&path);
        maybe_autocommit_structural_paths(
            autocommit,
            project_path.as_deref(),
            &space,
            StructuralChange::new(StructuralOp::CreateTemplate(template_name_for_commit(
                &space,
                &collection_path,
                title,
            ))),
            vec![abs_page_path(&space, root)],
        );
        Ok(path)
    }

    async fn delete_template(
        &self,
        space: String,
        collection_path: String,
        template_slug: String,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        let deleted = templates::delete(&space, &collection_path, &template_slug)?;
        maybe_autocommit_structural_paths(
            autocommit,
            project_path.as_deref(),
            &space,
            StructuralChange::new(StructuralOp::DeleteTemplate(template_name_for_commit(
                &space,
                &collection_path,
                deleted.title,
            ))),
            vec![abs_page_path(&space, &deleted.root_path)],
        );
        Ok(())
    }

    async fn duplicate_template(
        &self,
        space: String,
        collection_path: String,
        template_slug: String,
        project_path: Option<String>,
    ) -> Result<String, AppError> {
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        let duplicated = templates::duplicate(&space, &collection_path, &template_slug)?;
        let root = root_path_for_head(&duplicated.head_path);
        maybe_autocommit_structural_paths(
            autocommit,
            project_path.as_deref(),
            &space,
            StructuralChange::new(StructuralOp::DuplicateTemplate {
                old: template_name_for_commit(&space, &collection_path, duplicated.old_title),
                new: template_name_for_commit(&space, &collection_path, duplicated.new_title),
            }),
            vec![abs_page_path(&space, root)],
        );
        Ok(duplicated.head_path)
    }

    async fn instantiate_template(
        &self,
        space: String,
        collection_path: String,
        template_slug: String,
        parent_dir: String,
        initial_title: Option<String>,
        allocate_unique_title: Option<bool>,
        force_folder: bool,
        contextual_defaults: Option<indexmap::IndexMap<String, serde_json::Value>>,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        let contextual_defaults = contextual_defaults
            .map(|defaults| {
                defaults
                    .into_iter()
                    .map(|(field, value)| Ok((field, json_to_yaml_value(value)?)))
                    .collect::<Result<svode_core::page::frontmatter::FrontmatterFields, AppError>>()
            })
            .transpose()?;
        let instantiated = templates::instantiate(
            &space,
            &collection_path,
            &template_slug,
            &parent_dir,
            initial_title,
            allocate_unique_title.unwrap_or(false),
            force_folder,
            contextual_defaults,
        )?;
        let root = root_path_for_head(&instantiated.page.path);
        svode_core::index::update::publish_tree_or_repair(
            index_state,
            index_updates,
            self.page_git_cli().as_ref(),
            project_path.as_deref(),
            &space,
            root,
            "instantiate_template",
        )
        .await;
        let mut paths = page_paths_with_order(&space, [abs_page_path(&space, root)]);
        paths.extend(engine::unique_id_schema_path_for_item(
            &space,
            &instantiated.page.path,
        )?);
        maybe_autocommit_structural_paths(
            autocommit,
            project_path.as_deref(),
            &space,
            StructuralChange::new(StructuralOp::InstantiateTemplate {
                title: template_name_for_commit(
                    &space,
                    &collection_path,
                    instantiated.template_title,
                ),
                parent: if collection_has_sensitive_columns(&space, &collection_path) {
                    "collection".to_string()
                } else {
                    parent_dir
                },
            })
            .creating(page_entity(&space, root)),
            paths,
        );
        Ok(instantiated.page)
    }

    async fn set_default_template(
        &self,
        space: String,
        collection_path: String,
        template_slug: Option<String>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = templates::prepare_set_default(&space, &collection_path, template_slug)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            "Update collection templates",
            "Update collection templates",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn reorder_templates(
        &self,
        space: String,
        collection_path: String,
        new_order: Vec<String>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = templates::prepare_reorder(&space, &collection_path, new_order)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            "Update collection templates",
            "Update collection templates",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn add_view(
        &self,
        space: String,
        collection_path: String,
        view: View,
        position: Option<usize>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let default_message = format!("Add view \"{}\"", view.name());
        let mutation = engine::prepare_add_view(&space, &collection_path, view, position)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, default_message, "Update collection view");
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn rename_view(
        &self,
        space: String,
        collection_path: String,
        old_name: String,
        new_name: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_rename_view(&space, &collection_path, &old_name, &new_name)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Rename view \"{old_name}\" \u{2192} \"{new_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn update_view(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        patch: serde_json::Value,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let patch = json_to_yaml_value(patch)?;
        let mutation = engine::prepare_update_view(&space, &collection_path, &view_name, patch)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Update view \"{view_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn delete_view(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_delete_view(&space, &collection_path, &view_name)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Delete view \"{view_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn duplicate_view(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        new_name: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation =
            engine::prepare_duplicate_view(&space, &collection_path, &view_name, &new_name)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Duplicate view \"{view_name}\" \u{2192} \"{new_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn reorder_views(
        &self,
        space: String,
        collection_path: String,
        new_order: Vec<String>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_reorder_views(&space, &collection_path, new_order)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, "Reorder views", "Update collection view");
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn list_collection_view_items(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        include_nested: Option<bool>,
        project_path: Option<String>,
    ) -> Result<Vec<CollectionItemRead>, AppError> {
        let index_state = self.page_index();
        let watch = self.watch_host();
        let actor_catalog = watch.actor_catalog();
        let target = read::target_for_space(index_state, space, project_path.as_deref()).await?;
        let git_cli = self.page_git_cli();
        read::items_for_view(
            index_state,
            actor_catalog,
            git_cli.as_ref(),
            &target,
            &collection_path,
            &view_name,
            include_nested,
        )
        .await
    }

    async fn query_collection_items(
        &self,
        space: String,
        collection_path: String,
        filters: Option<Vec<Filter>>,
        sort: Option<Vec<Sort>>,
        include_nested: Option<bool>,
        limit: Option<i64>,
        offset: Option<i64>,
        project_path: Option<String>,
    ) -> Result<Vec<CollectionItemRead>, AppError> {
        let index_state = self.page_index();
        let watch = self.watch_host();
        let actor_catalog = watch.actor_catalog();
        let target = read::target_for_space(index_state, space, project_path.as_deref()).await?;
        let git_cli = self.page_git_cli();
        read::query_items(
            index_state,
            actor_catalog,
            git_cli.as_ref(),
            &target,
            &collection_path,
            filters,
            sort,
            include_nested,
            limit,
            offset,
        )
        .await
    }

    async fn resolve_relation(
        &self,
        space: String,
        relation: String,
        value: String,
        project_path: Option<String>,
    ) -> Result<Option<ResolvedRelation>, AppError> {
        let index_state = self.page_index();
        let target = read::target_for_space(index_state, space, project_path.as_deref()).await?;
        read::resolve_relation(index_state, &target, &relation, &value).await
    }

    async fn resolve_relations_batch(
        &self,
        space: String,
        relation: String,
        values: Vec<String>,
        project_path: Option<String>,
    ) -> Result<Vec<Option<ResolvedRelation>>, AppError> {
        let index_state = self.page_index();
        let target = read::target_for_space(index_state, space, project_path.as_deref()).await?;
        read::resolve_relations_batch(index_state, &target, &relation, &values).await
    }

    async fn query_relation_backlinks(
        &self,
        space: String,
        target_path: String,
        source_collection_path: Option<String>,
        source_column: Option<String>,
    ) -> Result<Vec<RelationBacklink>, AppError> {
        blocking(move || {
            Ok(engine::query_relation_backlinks(
                &space,
                &target_path,
                source_collection_path.as_deref(),
                source_column.as_deref(),
            )?)
        })
        .await
    }

    async fn diagnose_two_way_relation(
        &self,
        space: String,
        collection_path: String,
        column: String,
        project_path: Option<String>,
    ) -> Result<RelationTwoWayDiagnostics, AppError> {
        blocking(move || {
            Ok(engine::diagnose_two_way_relation_with_project(
                &space,
                &collection_path,
                &column,
                project_path.as_deref(),
            )?)
        })
        .await
    }

    async fn repair_two_way_relation(
        &self,
        space: String,
        collection_path: String,
        column: String,
        strategy: String,
        reverse_column: Option<String>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_repair_two_way_relation(
            &space,
            &collection_path,
            &column,
            &strategy,
            reverse_column.as_deref(),
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let message = if collection_has_sensitive_columns(&space, &collection_path) {
            "Update collection field".to_string()
        } else {
            format!("Repair two-way relation \"{column}\"")
        };
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        let reindex_space = space.clone();
        let watch = self.watch_host();
        let git_cli = self.page_git_cli();
        self.executor().spawn(async move {
            let index_state = watch.project_runtime().index();
            let index_updates = watch.project_runtime().index_updates();
            tracing::info!(
                "repair_two_way_relation: scheduling background full space reindex after relation repair"
            );
            svode_core::index::update::repair_space_dir(index_state, index_updates, git_cli.as_ref(), &reindex_space)
                .await;
        });
        Ok(())
    }

    async fn list_collections(&self, space: String) -> Result<Vec<CollectionInfo>, AppError> {
        blocking(move || Ok(engine::list_collections(&space)?)).await
    }
}

impl<T: PageHost> SchemaOperations for T {
    async fn add_schema_column(
        &self,
        space: String,
        collection_path: String,
        column: Column,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let default_message = if column.type_ == PropertyType::UniqueId {
            format!("Add and materialize unique_id \"{}\"", column.name)
        } else {
            format!("Add column \"{}\"", column.name)
        };
        let mutation = engine::prepare_add_schema_column(
            &space,
            &collection_path,
            column,
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, default_message, "Update collection field");
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn change_schema_type(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        new_type: PropertyType,
        conversion_strategy: Option<serde_json::Value>,
        project_path: Option<String>,
    ) -> Result<ChangeSchemaTypeResult, AppError> {
        let autocommit = self.page_autocommit();
        let was_sensitive = collection_has_sensitive_columns(&space, &collection_path);
        let default_message = format!(
            "Change column \"{column_name}\" type to {}",
            property_type_message(new_type)
        );
        let conversion_strategy = conversion_strategy.map(json_to_yaml_value).transpose()?;
        let mutation = engine::prepare_change_schema_type(
            &space,
            &collection_path,
            &column_name,
            new_type,
            conversion_strategy,
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let (schema, warnings) = outcome.value;
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            schema_commit_message_with_previous(
                &schema,
                was_sensitive,
                default_message,
                "Update collection field",
            ),
        )
        .await;
        Ok(ChangeSchemaTypeResult { schema, warnings })
    }

    async fn assign_unique_id(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_assign_unique_id(&space, &file_path)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let page = store::read(&space, &file_path)?;
        let _ = svode_core::index::update::publish_paths_or_repair(
            index_state,
            index_updates,
            self.page_git_cli().as_ref(),
            project_path.as_deref(),
            &space,
            vec![Path::new(&space).join(&page.path)],
            "assign_unique_id",
        )
        .await;
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            if page_in_sensitive_collection(&space, &page.path) {
                "Repair unique_id for collection entry".to_string()
            } else {
                format!("Repair unique_id for {}", page_history_name(&page.path))
            },
        )
        .await;
        Ok(page)
    }

    async fn normalize_unique_id_counter(
        &self,
        space: String,
        collection_path: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_normalize_unique_id_counter(&space, &collection_path)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            "Normalize unique_id counter".to_string(),
        )
        .await;
        Ok(schema)
    }

    async fn rename_schema_column(
        &self,
        space: String,
        collection_path: String,
        old_name: String,
        new_name: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let was_sensitive = collection_has_sensitive_columns(&space, &collection_path);
        let mutation = engine::prepare_rename_schema_column(
            &space,
            &collection_path,
            &old_name,
            &new_name,
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message_with_previous(
            &schema,
            was_sensitive,
            format!("Rename column \"{old_name}\" → \"{new_name}\""),
            "Rename sensitive field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn update_schema_column(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        patch: serde_json::Value,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let was_sensitive = collection_has_sensitive_columns(&space, &collection_path);
        let patch = json_to_yaml_value(patch)?;
        let mutation = engine::prepare_update_schema_column(
            &space,
            &collection_path,
            &column_name,
            patch,
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message_with_previous(
            &schema,
            was_sensitive,
            format!("Update column \"{column_name}\""),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn delete_schema_column(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        delete_values: Option<bool>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let was_sensitive = collection_has_sensitive_columns(&space, &collection_path);
        let delete_values = delete_values.unwrap_or(false);
        let mutation = engine::prepare_delete_schema_column(
            &space,
            &collection_path,
            &column_name,
            delete_values,
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let suffix = if delete_values { " and values" } else { "" };
        let message = schema_commit_message_with_previous(
            &schema,
            was_sensitive,
            format!("Delete column \"{column_name}\"{suffix}"),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn add_option(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        option: PropertyOption,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let default_message = format!("Add option \"{}\" to \"{column_name}\"", option.name);
        let mutation = engine::prepare_add_option(&space, &collection_path, column_name, option)?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, default_message, "Update collection field");
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn rename_option(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        old_option_name: String,
        new_option_name: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_rename_option(
            &space,
            &collection_path,
            column_name.clone(),
            old_option_name.clone(),
            new_option_name.clone(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!(
                "Rename option \"{column_name}\": \"{old_option_name}\" → \"{new_option_name}\""
            ),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn delete_option(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        option_name: String,
        delete_values: Option<bool>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let delete_values = delete_values.unwrap_or(false);
        let mutation = engine::prepare_delete_option(
            &space,
            &collection_path,
            column_name.clone(),
            option_name.clone(),
            delete_values,
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let suffix = if delete_values { " and values" } else { "" };
        let message = schema_commit_message(
            &schema,
            format!("Delete option \"{column_name}\": \"{option_name}\"{suffix}"),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn update_option(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        option_name: String,
        option: Option<PropertyOption>,
        patch: Option<serde_json::Value>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let patch = patch.map(json_to_yaml_value).transpose()?;
        let mutation = engine::prepare_update_option(
            &space,
            &collection_path,
            column_name.clone(),
            option_name.clone(),
            option,
            patch,
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Update option \"{column_name}\": \"{option_name}\""),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn promote_orphan(
        &self,
        space: String,
        collection_path: String,
        file_path: String,
        field: String,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation =
            engine::prepare_promote_orphan(&space, &collection_path, file_path, field.clone())?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Add column \"{field}\""),
            "Update collection field",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn clear_field_values(
        &self,
        space: String,
        collection_path: String,
        field: String,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_clear_field_values(&space, &collection_path, field.clone())?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let message = if collection_has_sensitive_columns(&space, &collection_path) {
            "Update collection field".to_string()
        } else {
            format!("Clear field \"{field}\" values")
        };
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(())
    }

    async fn clear_option_values(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        option_name: Option<String>,
        option_names: Option<Vec<String>>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        let mut names = option_names.unwrap_or_default();
        if let Some(option_name) = option_name {
            names.push(option_name);
        }
        names.sort();
        names.dedup();
        let mutation = engine::prepare_clear_option_values(
            &space,
            &collection_path,
            column_name.clone(),
            names.clone(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let message = if collection_has_sensitive_columns(&space, &collection_path) {
            "Update collection field".to_string()
        } else if names.len() == 1 {
            format!("Clear option \"{column_name}\": \"{}\" values", names[0])
        } else {
            format!("Clear option \"{column_name}\" values")
        };
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(())
    }

    async fn replace_option_values(
        &self,
        space: String,
        collection_path: String,
        column_name: String,
        old_option_name: String,
        new_option_name: String,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_replace_option_values(
            &space,
            &collection_path,
            column_name.clone(),
            old_option_name.clone(),
            new_option_name.clone(),
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let message = if collection_has_sensitive_columns(&space, &collection_path) {
            "Update collection field".to_string()
        } else {
            format!(
                "Replace option \"{column_name}\": \"{old_option_name}\" → \"{new_option_name}\""
            )
        };
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(())
    }

    async fn update_system_field_label(
        &self,
        space: String,
        collection_path: String,
        field: String,
        label: Option<String>,
        project_path: Option<String>,
    ) -> Result<CollectionSchema, AppError> {
        let autocommit = self.page_autocommit();
        let mutation = engine::prepare_update_system_field_label(
            &space,
            &collection_path,
            field.clone(),
            label,
        )?;
        let outcome = apply_collection_mutation(self, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Update system field \"{field}\""),
            "Update collection schema",
        );
        maybe_autocommit_schema(
            autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        Ok(schema)
    }

    async fn get_collection_schema(
        &self,
        space: String,
        collection_path: String,
    ) -> Result<CollectionSchema, AppError> {
        blocking(move || Ok(engine::read_collection_schema(&space, &collection_path)?)).await
    }
}
