use std::path::{Path, PathBuf};

use crate::error::AppError;
#[cfg(test)]
use crate::index::IndexKey;
use crate::index::IndexState;
use svode_core::index::service::{SearchResponse, SearchScope};

pub async fn search_by_title(
    state: &IndexState,
    project: PathBuf,
    query: String,
    scope: Option<SearchScope>,
    limit: Option<i64>,
) -> Result<SearchResponse, AppError> {
    Ok(
        svode_core::index::service::search_by_title(&state.core, project, query, scope, limit)
            .await?,
    )
}

pub async fn count_broken_links(state: &IndexState, project: &Path) -> Result<i64, AppError> {
    state.core.ensure_project_backlinks_built(project).await?;
    Ok(svode_core::index::service::count_broken_links(&state.core, project).await?)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn search_space_scope_deserializes_frontend_space_id() {
        let scope: SearchScope = serde_json::from_value(serde_json::json!({
            "kind": "space",
            "spaceId": "space-develop"
        }))
        .expect("deserialize frontend search scope payload");
        match scope {
            SearchScope::Space { space_id } => {
                assert_eq!(space_id.as_deref(), Some("space-develop"));
            }
            SearchScope::Project => panic!("expected Space scope"),
        }
    }

    #[tokio::test]
    async fn search_uses_cached_snapshot_while_reconciling_and_hides_private_members() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".svode")).unwrap();
        let project = temp.path().to_path_buf();
        let key = IndexKey::Root(project.clone());
        let state = IndexState::new();
        let pool = state.get_or_create(&key).await.unwrap();
        for (path, title, discoverable) in [
            ("visible-a.md", "Needle Alpha", 1),
            ("visible-b.md", "Needle Beta", 1),
            ("hidden.md", "Needle Secret", 0),
        ] {
            sqlx::query(
                "INSERT INTO pages (file_path,parent_path,title,description,body_preview,created,updated,collection_root_path,in_collection,is_item_head,is_discoverable,fields) VALUES (?,'',?,NULL,?,'2026-09-18T00:00:00Z','2026-09-18T00:00:00Z',NULL,0,0,?,'{}')",
            )
            .bind(path)
            .bind(title)
            .bind(format!("{title} body"))
            .bind(discoverable)
            .execute(&pool)
            .await
            .unwrap();
        }
        state
            .core
            .reconcile_active_flag(&key)
            .await
            .store(true, Ordering::SeqCst);

        let response = search_by_title(&state, project, "Needle".to_string(), None, Some(1))
            .await
            .unwrap();

        assert_eq!(response.indexed_spaces, 1);
        assert_eq!(response.total_spaces, 1);
        assert_eq!(response.items.len(), 1);
        assert_ne!(response.items[0].path, "hidden.md");
        assert!(!response.items[0].space_path.is_empty());
    }
}
