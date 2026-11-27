use svode_core::index::knowledge::{KnowledgeFilters, KnowledgeResponse, KnowledgeScope};
use svode_core::index::service::{SearchResponse, SearchScope};

use crate::Address;
use crate::error::AppError;
use crate::registry::operations;

operations! {
    capability Index;
    trait IndexOperations {
        ReindexSpace => reindex_space(project_path: String, space_id: Option<String>)
          -> (), AppError; Space, Change; |p| Address::Project(&p.project_path);
        ReindexProject => reindex_project(project_path: String)
          -> (), AppError; Project, Change; |p| Address::Project(&p.project_path);
        SearchProjectPagesByTitle => search_project_pages_by_title(project_path: String,
          query: String, scope: Option<SearchScope>, limit: Option<i64>)
          -> SearchResponse, AppError; Project, Read; |p| Address::Project(&p.project_path);
        CountBrokenLinks => count_broken_links(project_path: String)
          -> i64, AppError; Project, Read; |p| Address::Project(&p.project_path);
        GetKnowledgeDocuments => get_knowledge_documents(project_path: String,
          scope: Option<KnowledgeScope>, query: Option<String>, node_offset: Option<usize>,
          edge_offset: Option<usize>, node_limit: Option<usize>, edge_limit: Option<usize>,
          search_limit: Option<usize>, filters: Option<KnowledgeFilters>)
          -> KnowledgeResponse, AppError; Project, Read; |p| Address::Project(&p.project_path);
        SearchProjectFiles => search_project_files(project_path: String, query: String, limit: usize)
          -> Vec<String>, AppError; Project, Read; |p| Address::Project(&p.project_path);
    }
}
