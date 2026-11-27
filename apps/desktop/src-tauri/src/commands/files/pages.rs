//! Local runtime host for page reads, writes, and structural mutations.

use super::*;
use crate::runtime::LocalRuntime;
use svode_runtime::pages::{PageOperations, PageRead, PageSchemaRead, RestorePageInput};

fn list_content_tree_logged(space: &str) -> Result<Vec<TreeNode>, AppError> {
    let started = Instant::now();
    let space_name = path_name(space);
    let result = crate::space::content_tree::list_recursive(space);
    let duration_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(nodes) => tracing::info!(
            target: "svode::perf",
            event = "list_content_tree",
            space = %space_name,
            node_count = count_tree_nodes(nodes),
            duration_ms,
            "list_content_tree completed"
        ),
        Err(error) => tracing::info!(
            target: "svode::perf",
            event = "list_content_tree",
            space = %space_name,
            duration_ms,
            error_kind = error.kind(),
            "list_content_tree failed"
        ),
    }

    result
}

fn list_tree_children_logged(
    space: &str,
    parent_path: Option<&str>,
) -> Result<Vec<tree::TreeChildNode>, tree::TreeLoadError> {
    let started = Instant::now();
    let space_name = path_name(space);
    let parent_scope = if parent_path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .is_some()
    {
        "child"
    } else {
        "root"
    };
    let result = crate::space::content_tree::list_children_checked(space, parent_path);
    let duration_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(nodes) => tracing::info!(
            target: "svode::perf",
            event = "list_tree_children",
            space = %space_name,
            parent_scope,
            node_count = nodes.len(),
            duration_ms,
            "list_tree_children completed"
        ),
        Err(error) => tracing::info!(
            target: "svode::perf",
            event = "list_tree_children",
            space = %space_name,
            parent_scope,
            duration_ms,
            error = ?error,
            "list_tree_children failed"
        ),
    }

    result
}

pub(super) async fn page_schema_read(
    index_state: &IndexState,
    space: &str,
    file_path: &str,
) -> Result<Option<PageSchemaRead>, AppError> {
    let Some(response) = engine::schema_response(space, file_path)? else {
        return Ok(None);
    };
    let unique_id_duplicate = indexed_unique_id_duplicate(index_state, space, file_path).await;
    Ok(Some(PageSchemaRead {
        response,
        unique_id_duplicate,
    }))
}

#[derive(Clone, Copy)]
pub(super) enum WritePageAuthorization<'a> {
    App(&'a AppHandle),
    #[cfg(test)]
    Preauthorized,
}

/// Writes the body of a Page. The title, metadata and filename are not part
/// of a body write; they change through the Page field update.
pub(super) async fn write_page_body_shared(
    authorization: WritePageAuthorization<'_>,
    space: String,
    path: String,
    content: String,
    project_path: Option<String>,
    source_version: Option<String>,
    index_state: &IndexState,
    index_updates: &IndexUpdateState,
    nonces: &WriteNonceRegistry,
) -> Result<WriteResult, AppError> {
    let source_version = source_version.map(svode_core::page::SourceVersion::from_token);
    let request = svode_core::page::write::PageWrite {
        space: &space,
        path: &path,
        content: &content,
        title: None,
        icon: None,
        extra: None,
        metadata: None,
        field_batch: None,
        skip_rename: true,
        project: project_path.as_deref().filter(|path| !path.is_empty()),
        source_version: source_version.as_ref(),
    };
    let authorization_space = &space;
    crate::page::write(
        request,
        index_state,
        index_updates,
        nonces,
        |paths| async move {
            match authorization {
                WritePageAuthorization::App(app) => {
                    require_planned_mutation_paths(app, authorization_space, paths).await
                }
                #[cfg(test)]
                WritePageAuthorization::Preauthorized => {
                    let mut paths = paths;
                    paths.push(PathBuf::from(authorization_space));
                    Ok(paths)
                }
            }
        },
    )
    .await
    .map(|outcome| {
        // An editor edit during an agent turn keeps its own group (1.E).
        svode_core::git::versions::turns::editor_wrote(&outcome.changed_paths);
        outcome.result
    })
}

pub(super) async fn restore_page_file_shared<F, Fut>(
    space: String,
    path: String,
    content: String,
    project_path: Option<String>,
    index_state: &IndexState,
    index_updates: &IndexUpdateState,
    nonces: &WriteNonceRegistry,
    authorize: F,
) -> Result<WriteResult, AppError>
where
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let outcome = crate::page::restore(
        svode_core::page::write::PageRestore {
            space: &space,
            path: &path,
            content: &content,
            project: project_path.as_deref().filter(|path| !path.is_empty()),
        },
        index_state,
        index_updates,
        nonces,
        authorize,
    )
    .await?;
    // An editor edit during an agent turn keeps its own group (1.E).
    svode_core::git::versions::turns::editor_wrote(&outcome.changed_paths);
    Ok(outcome.result)
}

/// Validate the links of one Page against the whole Project, so links into
/// other Spaces resolve.
pub(super) async fn validate_project_links(
    index_state: &IndexState,
    project: &Path,
    space: &Path,
    path: &str,
) -> Result<Vec<LinkValidation>, AppError> {
    let source_space_id = index_state.core.space_id_for_dir(space).await;
    let abs = svode_core::git::path::contained_file(space, path)?;
    if !abs.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(abs)?;
    let links = svode_core::index::backlinks::parse_markdown_links(&content);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (url, _) in links {
        if !seen.insert(url.clone()) {
            continue;
        }
        let resolved = index_state
            .resolve_doc_link_path(project, source_space_id.as_deref(), path, &url)
            .await?;
        out.push(LinkValidation {
            url,
            exists: resolved.exists,
        });
    }
    Ok(out)
}

impl PageOperations for LocalRuntime<'_> {
    async fn list_content_tree(&self, space: String) -> Result<Vec<TreeNode>, AppError> {
        blocking(move || list_content_tree_logged(&space)).await
    }

    async fn list_tree_children(
        &self,
        space: String,
        parent_path: Option<String>,
    ) -> Result<Vec<tree::TreeChildNode>, tree::TreeLoadError> {
        blocking(move || Ok(list_tree_children_logged(&space, parent_path.as_deref())))
            .await
            .map_err(|source| tree::TreeLoadError::Unavailable {
                message: source.to_string(),
                source: Box::new(source),
            })?
    }

    async fn get_scope_owner_facts(
        &self,
        space: String,
        path: String,
    ) -> Result<svode_core::content_tree::owner::ScopeOwnerFacts, AppError> {
        Ok(svode_core::content_tree::owner::scope_owner_facts(
            Path::new(&space),
            &path,
        )?)
    }

    async fn get_page_detail_state(
        &self,
        space: String,
        path: String,
    ) -> Result<store::PageDetailState, AppError> {
        blocking(move || Ok(store::page_detail_state(Path::new(&space), &path)?)).await
    }

    async fn create_page(
        &self,
        space: String,
        parent_path: Option<String>,
        title: String,
        contextual_defaults: Option<indexmap::IndexMap<String, serde_json::Value>>,
        allocate_unique_title: Option<bool>,
        as_readme: Option<bool>,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        let authorization_space = space.clone();
        let outcome = crate::structure::create_page(
            svode_core::page::create::PageCreate {
                space,
                parent_path,
                title,
                body: None,
                icon: None,
                description: None,
                cover: None,
                properties: contextual_defaults,
                contextual_defaults: true,
                allocate_unique_title: allocate_unique_title.unwrap_or(false),
                as_readme: as_readme.unwrap_or(false),
                project: project_path,
                publish_projection: true,
            },
            &index_state,
            &index_updates,
            Some(&autocommit),
            |paths| require_planned_mutation_paths(app, &authorization_space, paths),
        )
        .await?;
        Ok(outcome.page)
    }

    async fn create_collection(
        &self,
        space: String,
        parent_path: Option<String>,
        title: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorization_space = space.clone();
        let outcome = crate::structure::create_collection(
            crate::structure::CollectionCreate {
                space,
                parent_path,
                title,
                body: None,
                icon: None,
                description: None,
                cover: None,
                schema: engine::default_collection_schema(),
                allocate_unique_title: true,
                project: project_path,
            },
            &index_state,
            &index_updates,
            Some(&autocommit),
            |paths| require_planned_mutation_paths(app, &authorization_space, paths),
        )
        .await?;
        Ok(outcome.collection)
    }

    async fn create_folder(
        &self,
        space: String,
        parent_path: Option<String>,
        name: String,
        project_path: Option<String>,
    ) -> Result<String, AppError> {
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        crate::structure::create_folder(
            &space,
            parent_path.as_deref(),
            &name,
            project_path.as_deref(),
            Some(&autocommit),
        )
    }

    async fn read_page(&self, space: String, path: String) -> Result<PageRead, AppError> {
        let index_state = self.app.state::<IndexState>();
        let mut page = store::read(&space, &path)?;
        apply_indexed_page_dates(&index_state, &space, &path, &mut page).await;
        Ok(page.into())
    }

    async fn get_page_schema(
        &self,
        space: String,
        file_path: String,
    ) -> Result<Option<PageSchemaRead>, AppError> {
        let index_state = self.app.state::<IndexState>();
        page_schema_read(&index_state, &space, &file_path).await
    }

    async fn update_page_field(
        &self,
        space: String,
        file_path: String,
        field: String,
        value: serde_json::Value,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let nonces = self.app.state::<Arc<WriteNonceRegistry>>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let fields = std::collections::BTreeMap::from([(field, value)]);
        let authorization_space = space.clone();
        // A title change may rename the Page file.
        let _changing = crate::navigation::path_change(&space);
        let outcome = crate::page::update_fields(
            PageFieldUpdate {
                space: &space,
                path: &file_path,
                project: project_path.as_deref().filter(|path| !path.is_empty()),
                values: &fields,
                intent: ItemFieldBatchIntent::Literal,
            },
            &index_state,
            &index_updates,
            &nonces,
            Some(&autocommit),
            |paths| require_planned_mutation_paths(app, &authorization_space, paths),
        )
        .await?;
        // An editor edit during an agent turn keeps its own group (1.E).
        svode_core::git::versions::turns::editor_wrote(&outcome.changed_paths);
        if outcome.page.path != outcome.source_path {
            crate::navigation::artifact_moved(
                app,
                &space,
                &outcome.source_path,
                &outcome.page.path,
            );
        }
        Ok(outcome.page)
    }

    async fn write_page_body(
        &self,
        space: String,
        path: String,
        content: String,
        project_path: Option<String>,
        source_version: Option<String>,
    ) -> Result<WriteResult, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let nonces = self.app.state::<Arc<WriteNonceRegistry>>();
        write_page_body_shared(
            WritePageAuthorization::App(app),
            space,
            path,
            content,
            project_path,
            source_version,
            &index_state,
            &index_updates,
            &nonces,
        )
        .await
    }

    /// Writes the source of an open Page whose file disappeared outside this
    /// window back to its path, creating the missing folders. The source is
    /// `content` as given, or the one a save of `page` would leave. Like a
    /// body write, the change stays pending for autocommit.
    async fn restore_page_file(
        &self,
        space: String,
        path: String,
        content: Option<String>,
        page: Option<RestorePageInput>,
        project_path: Option<String>,
    ) -> Result<WriteResult, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let nonces = self.app.state::<Arc<WriteNonceRegistry>>();
        let content = match (content, page) {
            (Some(content), None) => content,
            (None, Some(page)) => {
                let version = page
                    .source_version
                    .map(svode_core::page::SourceVersion::from_token);
                crate::page::restore_source(svode_core::page::write::PageRestoreSource {
                    space: &space,
                    path: &path,
                    body: &page.body,
                    meta: svode_core::page::write::PageRestoreMeta {
                        title: page.meta.title,
                        icon: page.meta.icon,
                        description: page.meta.description,
                        cover: page.meta.cover,
                        extra: page.meta.extra,
                    },
                    source_version: version.as_ref(),
                })
                .await?
            }
            _ => {
                return Err(AppError::General(
                    "restore_page_file takes either content or page".into(),
                ));
            }
        };
        let authorization_space = space.clone();
        restore_page_file_shared(
            space,
            path,
            content,
            project_path,
            &index_state,
            &index_updates,
            &nonces,
            |paths| require_planned_mutation_paths(app, &authorization_space, paths),
        )
        .await
    }

    async fn delete_content(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorized_paths =
            crate::structure::delete_mutation_paths(&space, project_path.as_deref(), &path)?;
        require_repository_mutation_paths(app, authorized_paths.clone()).await?;
        scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::delete(
                &space,
                &path,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_removed(app, &space);
        Ok(())
    }

    async fn rename_content(
        &self,
        space: String,
        from: String,
        to: String,
        project_path: Option<String>,
    ) -> Result<Vec<String>, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorized_paths = require_page_rename_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &from,
            &to,
        )
        .await?;
        let _changing = crate::navigation::path_change(&space);
        let renamed = scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::rename(
                &space,
                &from,
                &to,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_moved(app, &space, &renamed.old_path, &renamed.new_path);
        Ok(renamed.modified_paths)
    }

    async fn move_content(
        &self,
        space: String,
        from: String,
        to_parent: String,
        project_path: Option<String>,
    ) -> Result<MoveContentCommandResult, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorized_paths = require_page_move_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &from,
            &to_parent,
        )
        .await?;
        let _changing = crate::navigation::path_change(&space);
        let moved = scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::move_page(
                &space,
                &from,
                &to_parent,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_moved(app, &space, &moved.old_path, &moved.new_path);
        // The parents the move converted follow like a conversion of their own.
        for converted in &moved.converted_parents {
            crate::navigation::artifact_moved(
                app,
                &space,
                &converted.old_path,
                &converted.new_path,
            );
        }
        Ok(moved)
    }

    async fn get_backlinks(
        &self,
        space: String,
        target_path: String,
        project_path: Option<String>,
    ) -> Result<Vec<BacklinkInfo>, AppError> {
        let index_state = self.app.state::<IndexState>();
        let backlink_index = index_state
            .core
            .backlinks_for_space_dir(Path::new(&space))
            .await;
        if let Some(proj) = project_path.as_deref().filter(|p| !p.is_empty()) {
            index_state
                .ensure_project_backlinks_built(Path::new(proj))
                .await?;
        } else if !backlink_index.is_built() {
            backlink_index.build(Path::new(&space))?;
        }
        Ok(backlink_index.get_backlinks(&target_path))
    }

    async fn rebuild_backlinks(&self, space: String) -> Result<(), AppError> {
        let index_state = self.app.state::<IndexState>();
        let backlink_index = index_state
            .core
            .backlinks_for_space_dir(Path::new(&space))
            .await;
        Ok(backlink_index.build(Path::new(&space))?)
    }

    async fn validate_links(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<Vec<LinkValidation>, AppError> {
        let index_state = self.app.state::<IndexState>();
        if let Some(proj) = project_path.as_deref().filter(|p| !p.is_empty()) {
            validate_project_links(&index_state, Path::new(proj), Path::new(&space), &path).await
        } else {
            Ok(svode_core::index::backlinks::validate_links(
                Path::new(&space),
                &path,
            )?)
        }
    }
}
