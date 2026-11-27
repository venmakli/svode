use std::path::PathBuf;

use svode_runtime::index::IndexOperations;
use tauri::Manager;

use crate::error::AppError;
use crate::index::service;
use crate::index::update::IndexUpdateState;
use crate::index::{IndexKey, IndexState};
use crate::project_sessions::ProjectSessions;
use crate::runtime::LocalRuntime;
use svode_core::index::knowledge::{KnowledgeFilters, KnowledgeResponse, KnowledgeScope};
use svode_core::index::service::{SearchResponse, SearchScope};

impl IndexOperations for LocalRuntime<'_> {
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
        service::repair_space(
            &self.app.state::<IndexState>(),
            &self.app.state::<IndexUpdateState>(),
            &key,
        )
        .await
    }

    async fn reindex_project(&self, project_path: String) -> Result<(), AppError> {
        service::repair_project(
            self.app.state::<IndexState>().inner().clone(),
            self.app.state::<IndexUpdateState>().inner().clone(),
            &self.app.state::<ProjectSessions>(),
            PathBuf::from(project_path),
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
        service::search_by_title(
            &self.app.state::<IndexState>(),
            PathBuf::from(project_path),
            query,
            scope,
            limit,
        )
        .await
    }

    async fn count_broken_links(&self, project_path: String) -> Result<i64, AppError> {
        service::count_broken_links(
            &self.app.state::<IndexState>(),
            &PathBuf::from(project_path),
        )
        .await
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
        service::read_project_knowledge(
            &self.app.state::<IndexState>(),
            &self.app.state::<ProjectSessions>(),
            &PathBuf::from(project_path),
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
        let root = PathBuf::from(&project_path);
        if !root.is_absolute() || !root.is_dir() {
            return Err(AppError::PathNotAccessible(project_path));
        }
        let found = tauri::async_runtime::spawn_blocking(move || {
            svode_core::content_tree::find_project_files(&root, &query, limit.min(50))
        })
        .await
        .map_err(|error| AppError::General(format!("File search failed: {error}")))?;
        Ok(found
            .into_iter()
            .filter_map(|path| path.into_os_string().into_string().ok())
            .collect())
    }
}
