//! Page, structure, link and watch operations shared by both placements.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use svode_core::collections::engine::{self, ItemFieldBatchIntent};
use svode_core::collections::unique_id_duplicates::{
    UniqueIdDuplicate, unique_id_duplicate_of_item,
};
use svode_core::content_tree::{self as tree, TreeNode};
use svode_core::git::access::RepositoryAccessSnapshot;
use svode_core::git::autocommit::{AutocommitService, StructuralChange, StructuralOp};
use svode_core::git::cli::GitCli;
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_core::index::{
    backlinks::{BacklinkInfo, LinkValidation},
    state::IndexRuntimeState as IndexState,
    update::IndexUpdateState,
};
use svode_core::page::{
    fields::PageFieldUpdate,
    nonce::WriteNonceRegistry,
    store::{self, Page, WriteResult},
};
use svode_core::structure::{ConvertToCollectionOutcome, MovePageOutcome, order_path};
use tokio::runtime::Handle;

use super::{
    LinkFixSuggestion, LinkOperations, PageOperations, PageRead, PageSchemaRead, ResolvedDocLink,
    RestorePageInput, StructureOperations, TreeLoadError, WatchOperations, link_fix,
    link_resolution, structural, writes,
};
use crate::error::AppError;
use crate::subscriptions::SignalSubscriber;
use crate::watcher::WatchHost;
use structural::maybe_autocommit_structural_paths;

/// Effects of a placement around the common operation implementations.
pub trait PageHost: Sync {
    type Watch: WatchHost;
    type PathChange: PagePathChange;

    fn page_index(&self) -> &IndexState;
    fn page_updates(&self) -> &IndexUpdateState<'static>;
    fn page_nonces(&self) -> &WriteNonceRegistry;
    fn page_autocommit(&self) -> &AutocommitService;
    fn page_git_cli(&self) -> Option<GitCli>;
    fn authorize_mutation(
        &self,
        path: &Path,
    ) -> impl Future<Output = Result<RepositoryAccessSnapshot, AppError>> + Send;
    fn start_path_change(&self, space: &str, project: Option<&str>) -> Self::PathChange;
    fn artifact_removed(&self, space: &str, project: Option<&str>);
    fn watch_host(&self) -> Self::Watch;
    fn signal_subscriber(&self) -> Option<Arc<SignalSubscriber>>;
    fn executor(&self) -> Handle;
}

/// Host effects that follow an applied move while the path change remains held.
pub trait PagePathChange: Send {
    fn moved(&mut self, from: &str, to: &str, converted: bool);
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Background task failed: {error}")))?
}

async fn require_repository_mutation_paths(
    host: &impl PageHost,
    paths: Vec<PathBuf>,
) -> Result<(), AppError> {
    crate::git::access::require_each_repository(paths, |repository| async move {
        host.authorize_mutation(&repository).await
    })
    .await?;
    Ok(())
}

async fn scope_authorized_mutation_paths<F, T>(
    paths: Vec<PathBuf>,
    future: F,
) -> Result<T, AppError>
where
    F: Future<Output = Result<T, AppError>>,
{
    svode_core::git::access::scope_authorized_mutation_paths(paths, future, AppError::from).await
}

fn path_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<unknown>")
        .to_string()
}

fn count_tree_nodes(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + count_tree_nodes(&node.children))
        .sum()
}

pub async fn apply_indexed_page_dates(
    index_state: &IndexState,
    space: &str,
    path: &str,
    page: &mut Page,
) {
    let Ok(normalized) = normalize_repo_relative(path, RootMode::Reject) else {
        return;
    };
    let Some(key) = index_state.key_for_space_dir(Path::new(space)).await else {
        return;
    };
    let Ok(pool) = index_state.get_or_create(&key).await else {
        return;
    };
    svode_core::page::indexed_dates::apply_indexed_dates(&pool, &normalized, page).await;
}

/// The duplicate mark of a Collection item while its Space index is open;
/// without the index the item has none.
async fn indexed_unique_id_duplicate(
    index_state: &IndexState,
    space: &str,
    path: &str,
) -> Option<UniqueIdDuplicate> {
    let key = index_state.key_for_space_dir(Path::new(space)).await?;
    let pool = index_state.get_or_create(&key).await.ok()?;
    unique_id_duplicate_of_item(&pool, space, path)
        .await
        .inspect_err(|e| tracing::warn!("unique_id duplicate check failed for {path}: {e}"))
        .ok()
        .flatten()
}

async fn require_planned_mutation_paths(
    host: &impl PageHost,
    space: &str,
    mut paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, AppError> {
    svode_core::git::version_context::admit_mutation_paths(&paths).await?;
    paths.push(PathBuf::from(space));
    require_repository_mutation_paths(host, paths.clone()).await?;
    Ok(paths)
}

async fn require_page_move_mutation_plan(
    host: &impl PageHost,
    index_state: &IndexState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to_parent: &str,
) -> Result<Vec<PathBuf>, AppError> {
    let paths =
        structural::move_page_mutation_paths(index_state, space, project_path, from, to_parent)
            .await?;
    require_planned_mutation_paths(host, space, paths).await
}

async fn require_page_rename_mutation_plan(
    host: &impl PageHost,
    index_state: &IndexState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    to: &str,
) -> Result<Vec<PathBuf>, AppError> {
    let paths =
        structural::rename_mutation_paths(index_state, space, project_path, from, to).await?;
    require_planned_mutation_paths(host, space, paths).await
}

async fn require_page_backlink_mutation_plan(
    host: &impl PageHost,
    index_state: &IndexState,
    space: &str,
    project_path: Option<&str>,
    from: &str,
    folder_rename: bool,
) -> Result<Vec<PathBuf>, AppError> {
    let paths =
        structural::backlink_mutation_paths(index_state, space, project_path, from, folder_rename)
            .await?;
    svode_core::git::version_context::admit_mutation_paths(&paths).await?;
    require_repository_mutation_paths(host, paths.clone()).await?;
    Ok(paths)
}

async fn require_convert_to_collection_mutation_plan(
    host: &impl PageHost,
    index_state: &IndexState,
    space: &str,
    project_path: Option<&str>,
    path: &str,
) -> Result<Vec<PathBuf>, AppError> {
    let path = normalize_repo_relative(path, RootMode::Reject)?;
    let source = Path::new(space).join(&path);
    let needs_leaf_move = source.is_file()
        && !source
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("README.md"));
    if needs_leaf_move {
        require_page_backlink_mutation_plan(host, index_state, space, project_path, &path, false)
            .await
    } else {
        require_planned_mutation_paths(host, space, Vec::new()).await
    }
}

fn nested_page_path(path: &str) -> Result<String, AppError> {
    let path = normalize_repo_relative(path, RootMode::Reject)?;
    if Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("README.md"))
    {
        return Ok(path);
    }
    let stem = Path::new(&path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| AppError::General("invalid entry filename".to_string()))?;
    let parent = Path::new(&path).parent().unwrap_or(Path::new(""));
    Ok(if parent.as_os_str().is_empty() {
        format!("{stem}/README.md")
    } else {
        format!("{}/{stem}/README.md", parent.to_string_lossy())
    })
}

fn leaf_page_path(path: &str) -> Result<String, AppError> {
    let path = normalize_repo_relative(path, RootMode::Reject)?;
    let folder = Path::new(&path)
        .parent()
        .ok_or_else(|| AppError::General("entry has no parent folder".to_string()))?;
    let folder_name = folder
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::General("invalid folder name".to_string()))?;
    let parent = folder.parent().unwrap_or(Path::new(""));
    Ok(if parent.as_os_str().is_empty() {
        format!("{folder_name}.md")
    } else {
        format!("{}/{folder_name}.md", parent.to_string_lossy())
    })
}

fn list_content_tree_logged(space: &str) -> Result<Vec<TreeNode>, AppError> {
    let started = Instant::now();
    let space_name = path_name(space);
    let result = tree::build_tree(space).map_err(AppError::from);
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
) -> Result<Vec<tree::TreeChildNode>, TreeLoadError> {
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
    let result = tree::list_tree_children_checked(space, parent_path).map_err(TreeLoadError::from);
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

pub async fn page_schema_read(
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

/// Writes the body of a Page. The title, metadata and filename are not part
/// of a body write; they change through the Page field update.
pub async fn write_page_body_shared<F, Fut>(
    space: String,
    path: String,
    content: String,
    project_path: Option<String>,
    source_version: Option<String>,
    index_state: &IndexState,
    index_updates: &IndexUpdateState<'_>,
    nonces: &WriteNonceRegistry,
    autocommit: Option<&AutocommitService>,
    authorize: F,
) -> Result<WriteResult, AppError>
where
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: Future<Output = Result<Vec<PathBuf>, AppError>>,
{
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
    writes::write(request, index_state, index_updates, nonces, authorize)
        .await
        .map(|outcome| {
            // An editor edit during an agent turn keeps its own group (1.E).
            svode_core::git::versions::turns::editor_wrote(&outcome.changed_paths);
            if let Some(autocommit) = autocommit {
                autocommit.record_managed_paths(
                    project_path.as_deref(),
                    &space,
                    &outcome.changed_paths,
                );
            }
            outcome.result
        })
}

pub async fn restore_page_file_shared<F, Fut>(
    space: String,
    path: String,
    content: String,
    project_path: Option<String>,
    index_state: &IndexState,
    index_updates: &IndexUpdateState<'_>,
    nonces: &WriteNonceRegistry,
    autocommit: Option<&AutocommitService>,
    authorize: F,
) -> Result<WriteResult, AppError>
where
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let outcome = writes::restore(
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
    if let Some(autocommit) = autocommit {
        autocommit.record_managed_paths(project_path.as_deref(), &space, &outcome.changed_paths);
    }
    Ok(outcome.result)
}

/// Validate the links of one Page against the whole Project, so links into
/// other Spaces resolve.
pub async fn validate_project_links(
    index_state: &IndexState,
    project: &Path,
    space: &Path,
    path: &str,
) -> Result<Vec<LinkValidation>, AppError> {
    let source_space_id = index_state.space_id_for_dir(space).await;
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
        let resolved = link_resolution::resolve_doc_link_path(
            index_state,
            project,
            source_space_id.as_deref(),
            path,
            &url,
        )
        .await?;
        out.push(LinkValidation {
            url,
            exists: resolved.exists,
        });
    }
    Ok(out)
}

impl<T: PageHost> PageOperations for T {
    async fn list_content_tree(&self, space: String) -> Result<Vec<TreeNode>, AppError> {
        blocking(move || list_content_tree_logged(&space)).await
    }

    async fn list_tree_children(
        &self,
        space: String,
        parent_path: Option<String>,
    ) -> Result<Vec<tree::TreeChildNode>, TreeLoadError> {
        blocking(move || Ok(list_tree_children_logged(&space, parent_path.as_deref())))
            .await
            .map_err(|source| TreeLoadError::Unavailable {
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
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorization_space = space.clone();
        let outcome = structural::create_page(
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
            index_state,
            index_updates,
            Some(autocommit),
            |paths| require_planned_mutation_paths(self, &authorization_space, paths),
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
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorization_space = space.clone();
        let outcome = structural::create_collection(
            structural::CollectionCreate {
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
            index_state,
            index_updates,
            Some(autocommit),
            |paths| require_planned_mutation_paths(self, &authorization_space, paths),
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
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        structural::create_folder(
            &space,
            parent_path.as_deref(),
            &name,
            project_path.as_deref(),
            Some(autocommit),
        )
    }

    async fn read_page(&self, space: String, path: String) -> Result<PageRead, AppError> {
        let index_state = self.page_index();
        let mut page = store::read(&space, &path)?;
        apply_indexed_page_dates(index_state, &space, &path, &mut page).await;
        Ok(page.into())
    }

    async fn get_page_schema(
        &self,
        space: String,
        file_path: String,
    ) -> Result<Option<PageSchemaRead>, AppError> {
        let index_state = self.page_index();
        page_schema_read(index_state, &space, &file_path).await
    }

    async fn update_page_field(
        &self,
        space: String,
        file_path: String,
        field: String,
        value: serde_json::Value,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let nonces = self.page_nonces();
        let autocommit = self.page_autocommit();
        let fields = std::collections::BTreeMap::from([(field, value)]);
        let authorization_space = space.clone();
        // A title change may rename the Page file.
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let outcome = writes::update_fields(
            PageFieldUpdate {
                space: &space,
                path: &file_path,
                project: project_path.as_deref().filter(|path| !path.is_empty()),
                values: &fields,
                intent: ItemFieldBatchIntent::Literal,
            },
            index_state,
            index_updates,
            nonces,
            Some(autocommit),
            |paths| require_planned_mutation_paths(self, &authorization_space, paths),
        )
        .await?;
        // An editor edit during an agent turn keeps its own group (1.E).
        svode_core::git::versions::turns::editor_wrote(&outcome.changed_paths);
        if outcome.page.path == outcome.source_path {
            autocommit.record_managed_paths(
                project_path.as_deref(),
                &space,
                &outcome.changed_paths,
            );
        }
        if outcome.page.path != outcome.source_path {
            changing.moved(&outcome.source_path, &outcome.page.path, false);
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
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let nonces = self.page_nonces();
        let space_for_authorization = space.clone();
        write_page_body_shared(
            space,
            path,
            content,
            project_path,
            source_version,
            index_state,
            index_updates,
            nonces,
            Some(self.page_autocommit()),
            |paths| require_planned_mutation_paths(self, &space_for_authorization, paths),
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
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let nonces = self.page_nonces();
        let content = match (content, page) {
            (Some(content), None) => content,
            (None, Some(page)) => {
                let version = page
                    .source_version
                    .map(svode_core::page::SourceVersion::from_token);
                writes::restore_source(svode_core::page::write::PageRestoreSource {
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
            index_state,
            index_updates,
            nonces,
            Some(self.page_autocommit()),
            |paths| require_planned_mutation_paths(self, &authorization_space, paths),
        )
        .await
    }

    async fn delete_content(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorized_paths =
            structural::delete_mutation_paths(&space, project_path.as_deref(), &path)?;
        require_repository_mutation_paths(self, authorized_paths.clone()).await?;
        scope_authorized_mutation_paths(authorized_paths, async {
            structural::delete(
                &space,
                &path,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        self.artifact_removed(&space, project_path.as_deref());
        Ok(())
    }

    async fn rename_content(
        &self,
        space: String,
        from: String,
        to: String,
        project_path: Option<String>,
    ) -> Result<Vec<String>, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorized_paths = require_page_rename_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &from,
            &to,
        )
        .await?;
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let renamed = scope_authorized_mutation_paths(authorized_paths, async {
            structural::rename(
                &space,
                &from,
                &to,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        changing.moved(&renamed.old_path, &renamed.new_path, false);
        Ok(renamed.modified_paths)
    }

    async fn move_content(
        &self,
        space: String,
        from: String,
        to_parent: String,
        project_path: Option<String>,
    ) -> Result<MovePageOutcome, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorized_paths = require_page_move_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &from,
            &to_parent,
        )
        .await?;
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let moved = scope_authorized_mutation_paths(authorized_paths, async {
            structural::move_page(
                &space,
                &from,
                &to_parent,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        changing.moved(&moved.old_path, &moved.new_path, false);
        // The parents the move converted follow like a conversion of their own.
        for converted in &moved.converted_parents {
            changing.moved(&converted.old_path, &converted.new_path, true);
        }
        Ok(moved)
    }

    async fn get_backlinks(
        &self,
        space: String,
        target_path: String,
        project_path: Option<String>,
    ) -> Result<Vec<BacklinkInfo>, AppError> {
        let index_state = self.page_index();
        let backlink_index = index_state.backlinks_for_space_dir(Path::new(&space)).await;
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
        let index_state = self.page_index();
        let backlink_index = index_state.backlinks_for_space_dir(Path::new(&space)).await;
        Ok(backlink_index.build(Path::new(&space))?)
    }

    async fn validate_links(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<Vec<LinkValidation>, AppError> {
        let index_state = self.page_index();
        if let Some(proj) = project_path.as_deref().filter(|p| !p.is_empty()) {
            validate_project_links(index_state, Path::new(proj), Path::new(&space), &path).await
        } else {
            Ok(svode_core::index::backlinks::validate_links(
                Path::new(&space),
                &path,
            )?)
        }
    }
}

impl<T: PageHost> StructureOperations for T {
    async fn convert_page_to_folder(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let _new_path = nested_page_path(&file_path)?;
        let authorized_paths = require_page_backlink_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &file_path,
            false,
        )
        .await?;
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            structural::convert_to_folder(
                &space,
                &file_path,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        changing.moved(&result.old_path, &result.page.path, true);
        Ok(result.page)
    }

    async fn convert_to_collection(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<ConvertToCollectionOutcome, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorized_paths = require_convert_to_collection_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &path,
        )
        .await?;
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            structural::convert_to_collection(
                &space,
                &path,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        changing.moved(&result.old_path, &result.collection_path, true);
        Ok(result)
    }

    async fn convert_page_to_leaf(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let _new_path = leaf_page_path(&file_path)?;
        let authorized_paths = require_page_backlink_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &file_path,
            false,
        )
        .await?;
        let mut changing = self.start_path_change(&space, project_path.as_deref());
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            structural::convert_to_leaf(
                &space,
                &file_path,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?;
        changing.moved(&result.old_path, &result.page.path, true);
        Ok(result.page)
    }

    async fn convert_bare_folder_to_collection(
        &self,
        space: String,
        folder_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        let authorized_paths = require_convert_to_collection_mutation_plan(
            self,
            index_state,
            &space,
            project_path.as_deref(),
            &folder_path,
        )
        .await?;
        Ok(scope_authorized_mutation_paths(authorized_paths, async {
            structural::convert_to_collection(
                &space,
                &folder_path,
                project_path.as_deref(),
                index_state,
                index_updates,
                Some(autocommit),
            )
            .await
        })
        .await?
        .page)
    }

    async fn duplicate_page(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let index_state = self.page_index();
        let index_updates = self.page_updates();
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        structural::duplicate(
            &space,
            &file_path,
            project_path.as_deref(),
            index_state,
            index_updates,
            Some(autocommit),
        )
        .await
    }
}

/// The authorized part of [`save_tree_order`]: write the sections and record
/// an automatic version only when the file changed.
pub async fn save_order_sections(
    space: &str,
    sections: BTreeMap<String, Vec<String>>,
    project_path: Option<&str>,
    autocommit: &AutocommitService,
) -> Result<(), AppError> {
    let changed = scope_authorized_mutation_paths(vec![PathBuf::from(space)], async {
        Ok(tree::replace_order_sections(Path::new(space), sections)?)
    })
    .await?;
    if changed {
        maybe_autocommit_structural_paths(
            autocommit,
            project_path,
            space,
            StructuralChange::new(StructuralOp::Reorder),
            vec![order_path(space)],
        );
    }
    Ok(())
}

impl<T: PageHost> LinkOperations for T {
    /// Replace the passed order sections of a Space (folder key -> child names);
    /// other sections of its order.json stay as they are.
    async fn save_tree_order(
        &self,
        space: String,
        order: BTreeMap<String, Vec<String>>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        self.authorize_mutation(Path::new(&space)).await?;
        save_order_sections(&space, order, project_path.as_deref(), autocommit).await
    }

    async fn resolve_doc_link(
        &self,
        project_path: String,
        source_space_id: Option<String>,
        source_path: String,
        url: String,
    ) -> Result<ResolvedDocLink, AppError> {
        let index_state = self.page_index();
        link_resolution::resolve_doc_link(
            index_state,
            Path::new(&project_path),
            source_space_id.as_deref(),
            &source_path,
            &url,
        )
        .await
    }

    async fn make_relative_link(
        &self,
        source_doc_path: String,
        target_doc_path: String,
    ) -> Result<String, AppError> {
        Ok(svode_core::index::backlinks::make_relative_link_between(
            Path::new(&source_doc_path),
            Path::new(&target_doc_path),
        ))
    }

    async fn suggest_link_fix(
        &self,
        project_path: String,
        target_space_id: Option<String>,
        broken_path: String,
    ) -> Result<Vec<LinkFixSuggestion>, AppError> {
        let index_state = self.page_index();
        let project = Path::new(&project_path);
        let target_dir = index_state
            .space_path_of(project, target_space_id.as_deref())
            .await?;
        let broken_path = normalize_repo_relative(&broken_path, RootMode::Reject)?;

        let cli = self.page_git_cli();
        link_fix::suggestions(cli.as_ref(), &target_dir, &broken_path).await
    }
}

impl<T: PageHost> WatchOperations for T {
    async fn watch_space(&self, space: String, watch_files: Option<bool>) -> Result<(), AppError> {
        let subscriber = self
            .signal_subscriber()
            .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?;
        let host = self.watch_host();
        let executor = self.executor();
        let watch_files = watch_files.unwrap_or(true);
        blocking(move || subscriber.watch(host, executor, space, watch_files)).await
    }

    async fn unwatch_space(&self, space: String) -> Result<(), AppError> {
        let Some(subscriber) = self.signal_subscriber() else {
            return Ok(());
        };
        blocking(move || {
            subscriber.unwatch(&space);
            Ok(())
        })
        .await
    }
}
