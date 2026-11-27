//! Embedded Desktop host for Collection operations.

use super::*;
use crate::runtime::LocalRuntime;
use svode_runtime::actors::ActorCandidateOperations;
use svode_runtime::collections::{CollectionItemRead, CollectionOperations};

impl CollectionOperations for LocalRuntime<'_> {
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let paths = templates::create_mutation_paths(&space, &collection_path, &title, kind, None)?;
        let authorized = require_planned_mutation_paths(app, &space, paths).await?;
        let path = scope_authorized_mutation_paths(authorized, async {
            templates::create(&space, &collection_path, &title, kind, None)
                .map(|created| created.head_path)
                .map_err(AppError::from)
        })
        .await?;
        let root = root_path_for_head(&path);
        maybe_autocommit_structural_paths(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        let deleted = templates::delete(&space, &collection_path, &template_slug)?;
        maybe_autocommit_structural_paths(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        let duplicated = templates::duplicate(&space, &collection_path, &template_slug)?;
        let root = root_path_for_head(&duplicated.head_path);
        maybe_autocommit_structural_paths(
            &autocommit,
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
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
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
        crate::index::update::publish_tree_or_repair(
            &index_state,
            &index_updates,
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
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = templates::prepare_set_default(&space, &collection_path, template_slug)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            "Update collection templates",
            "Update collection templates",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = templates::prepare_reorder(&space, &collection_path, new_order)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            "Update collection templates",
            "Update collection templates",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let default_message = format!("Add view \"{}\"", view.name());
        let mutation = engine::prepare_add_view(&space, &collection_path, view, position)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, default_message, "Update collection view");
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = engine::prepare_rename_view(&space, &collection_path, &old_name, &new_name)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Rename view \"{old_name}\" \u{2192} \"{new_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let patch = json_to_yaml_value(patch)?;
        let mutation = engine::prepare_update_view(&space, &collection_path, &view_name, patch)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Update view \"{view_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = engine::prepare_delete_view(&space, &collection_path, &view_name)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Delete view \"{view_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation =
            engine::prepare_duplicate_view(&space, &collection_path, &view_name, &new_name)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(
            &schema,
            format!("Duplicate view \"{view_name}\" \u{2192} \"{new_name}\""),
            "Update collection view",
        );
        maybe_autocommit_schema(
            &autocommit,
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = engine::prepare_reorder_views(&space, &collection_path, new_order)?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let schema = outcome.value;
        let message = schema_commit_message(&schema, "Reorder views", "Update collection view");
        maybe_autocommit_schema(
            &autocommit,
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
        let index_state = self.app.state::<IndexState>();
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let target = read::target_for_space(&index_state, space, project_path.as_deref()).await?;
        let git_cli = git_state.detected().cloned();
        read::items_for_view(
            &index_state,
            &actor_catalog,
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
        let index_state = self.app.state::<IndexState>();
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let target = read::target_for_space(&index_state, space, project_path.as_deref()).await?;
        let git_cli = git_state.detected().cloned();
        read::query_items(
            &index_state,
            &actor_catalog,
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
        let index_state = self.app.state::<IndexState>();
        let target = read::target_for_space(&index_state, space, project_path.as_deref()).await?;
        read::resolve_relation(&index_state, &target, &relation, &value).await
    }

    async fn resolve_relations_batch(
        &self,
        space: String,
        relation: String,
        values: Vec<String>,
        project_path: Option<String>,
    ) -> Result<Vec<Option<ResolvedRelation>>, AppError> {
        let index_state = self.app.state::<IndexState>();
        let target = read::target_for_space(&index_state, space, project_path.as_deref()).await?;
        read::resolve_relations_batch(&index_state, &target, &relation, &values).await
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
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let mutation = engine::prepare_repair_two_way_relation(
            &space,
            &collection_path,
            &column,
            &strategy,
            reverse_column.as_deref(),
            project_path.as_deref(),
        )?;
        let outcome = apply_collection_mutation(app, &space, mutation).await?;
        let message = if collection_has_sensitive_columns(&space, &collection_path) {
            "Update collection field".to_string()
        } else {
            format!("Repair two-way relation \"{column}\"")
        };
        maybe_autocommit_schema(
            &autocommit,
            project_path.as_deref(),
            &space,
            outcome.changed_paths,
            message,
        )
        .await;
        let reindex_space = space.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let index_state = app.state::<IndexState>();
            let index_updates = app.state::<IndexUpdateState>();
            tracing::info!(
                "repair_two_way_relation: scheduling background full space reindex after relation repair"
            );
            crate::index::update::repair_space_dir(&index_state, &index_updates, &reindex_space)
                .await;
        });
        Ok(())
    }

    async fn list_collections(&self, space: String) -> Result<Vec<CollectionInfo>, AppError> {
        blocking(move || Ok(engine::list_collections(&space)?)).await
    }
}

impl ActorCandidateOperations for LocalRuntime<'_> {
    async fn list_actors(
        &self,
        space_path: String,
        all_time: Option<bool>,
    ) -> Result<Vec<ActorCandidate>, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        read::actors(
            &actor_catalog,
            &cli,
            Path::new(&space_path),
            all_time.unwrap_or(false),
        )
        .await
    }

    async fn refresh_actors(&self, space_path: String) -> Result<Vec<ActorCandidate>, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        read::refresh_actors(&actor_catalog, &cli, Path::new(&space_path), false).await
    }
}
