use std::path::{Path, PathBuf};
use svode_core::index::knowledge::{KnowledgeFilters, KnowledgeResponse, KnowledgeScope};
use svode_core::index::service::{SearchResponse, SearchScope};
use svode_core::index::{IndexKey, service};

use crate::error::AppError;
use crate::registry::operations;
use crate::{Address, project_runtime::ProjectRuntime};

operations! {
    capability Index;
    trait IndexOperations {
        ReindexSpace => reindex_space(project_path: String, space_id: Option<String>)
          -> (), AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        ReindexProject => reindex_project(project_path: String)
          -> (), AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        SearchProjectPagesByTitle => search_project_pages_by_title(project_path: String,
          query: String, scope: Option<SearchScope>, limit: Option<i64>)
          -> SearchResponse, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        CountBrokenLinks => count_broken_links(project_path: String)
          -> i64, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        GetKnowledgeDocuments => get_knowledge_documents(project_path: String,
          scope: Option<KnowledgeScope>, query: Option<String>, node_offset: Option<usize>,
          edge_offset: Option<usize>, node_limit: Option<usize>, edge_limit: Option<usize>,
          search_limit: Option<usize>, filters: Option<KnowledgeFilters>)
          -> KnowledgeResponse, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        SearchProjectFiles => search_project_files(project_path: String, query: String, limit: usize)
          -> Vec<String>, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
}

/// Both placements use the ProjectRuntime's existing cache, lifecycle and update owner.
pub trait IndexHost: Sync {
    type Claim: Send;

    /// Hold the physical owner while Search reconciles a potentially unserved
    /// project's derived cache. This must not open its operational stores.
    fn index_claim(
        &self,
        project: &Path,
    ) -> impl std::future::Future<Output = Result<Self::Claim, AppError>> + Send;

    fn index_project_runtime(&self) -> &ProjectRuntime;
    fn index_short_session_services(
        &self,
    ) -> Option<svode_core::runtime::session::SharedProjectSessionServices> {
        None
    }
    fn index_files_project_relative(&self) -> bool {
        false
    }
}

impl<T: IndexHost> IndexOperations for T {
    async fn reindex_space(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<(), AppError> {
        let project = PathBuf::from(project_path);
        let key = match space_id {
            Some(space_id) => IndexKey::Space { project, space_id },
            None => IndexKey::Root(project),
        };
        Ok(self.index_project_runtime().repair_space(&key).await?)
    }
    async fn reindex_project(&self, project_path: String) -> Result<(), AppError> {
        let _claim = self.index_claim(Path::new(&project_path)).await?;
        self.index_project_runtime()
            .repair_project_with_services(
                Path::new(&project_path),
                self.index_short_session_services(),
            )
            .await;
        Ok(())
    }
    async fn search_project_pages_by_title(
        &self,
        project_path: String,
        query: String,
        scope: Option<SearchScope>,
        limit: Option<i64>,
    ) -> Result<SearchResponse, AppError> {
        Ok(service::search_by_title(
            self.index_project_runtime().index(),
            PathBuf::from(project_path),
            query,
            scope,
            limit,
        )
        .await?)
    }
    async fn count_broken_links(&self, project_path: String) -> Result<i64, AppError> {
        let index = self.index_project_runtime().index();
        let project = Path::new(&project_path);
        index.ensure_project_backlinks_built(project).await?;
        Ok(service::count_broken_links(index, project).await?)
    }
    async fn get_knowledge_documents(
        &self,
        project_path: String,
        scope: Option<KnowledgeScope>,
        query: Option<String>,
        node_offset: Option<usize>,
        edge_offset: Option<usize>,
        node_limit: Option<usize>,
        edge_limit: Option<usize>,
        search_limit: Option<usize>,
        filters: Option<KnowledgeFilters>,
    ) -> Result<KnowledgeResponse, AppError> {
        let _claim = self.index_claim(Path::new(&project_path)).await?;
        self.index_project_runtime()
            .read_project_knowledge_with_services(
                Path::new(&project_path),
                self.index_short_session_services(),
                scope,
                query.as_deref(),
                node_offset,
                edge_offset,
                node_limit,
                edge_limit,
                search_limit,
                filters.unwrap_or_default(),
            )
            .await
    }
    async fn search_project_files(
        &self,
        project_path: String,
        query: String,
        limit: usize,
    ) -> Result<Vec<String>, AppError> {
        let relative = self.index_files_project_relative();
        let root = PathBuf::from(&project_path);
        let found = tokio::task::spawn_blocking(move || {
            if !root.is_absolute() || !root.is_dir() {
                return Err(AppError::PathNotAccessible(project_path));
            }
            let files = svode_core::content_tree::find_project_files(&root, &query, limit.min(50));
            if relative {
                Ok(files
                    .into_iter()
                    .filter_map(|path| {
                        svode_core::git::path::repo_relative_from_base(
                            &root,
                            &path,
                            svode_core::git::path::RootMode::Reject,
                        )
                        .ok()
                        .map(PathBuf::from)
                    })
                    .collect())
            } else {
                Ok(files)
            }
        })
        .await
        .map_err(|error| AppError::General(format!("File search failed: {error}")))??;
        Ok(found
            .into_iter()
            .filter_map(|path| path.into_os_string().into_string().ok())
            .collect())
    }
}
