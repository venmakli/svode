use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::SqlitePool;

use super::freshness::IndexPreparation;
use super::manifest::SourceManifestRecord;
use super::model::{IndexedPage, KnowledgeArtifact};
use super::reconcile::{RECONCILE_ATTEMPTS, ReconcileOutcome, reconcile_pool_with_source};
use super::state::IndexRuntimeState;
use super::{CurrentShortSourceGuard, IndexError, IndexKey, check_short_source};
use crate::page::dates::GitDateExecutor;
use crate::routines::RoutineStoreError;
use crate::routines::model::{CollectionEventOrigin, ResolvedRoutineOwner};
use crate::routines::observation::{self, ObservationError};
use crate::routines::store_state::{CurrentShortRoutineStore, RoutineStoreState};

#[derive(Debug, thiserror::Error)]
pub enum IndexUpdateError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Routine(#[from] RoutineStoreError),
    #[error(transparent)]
    Observation(#[from] ObservationError),
}

#[derive(Clone, Copy)]
pub(crate) enum ReconcileTarget<'a> {
    IndexOnly(Option<&'a dyn CurrentShortSourceGuard>),
    WithProjection(Option<&'a CurrentShortRoutineStore<'a>>),
}

impl ReconcileTarget<'_> {
    pub(crate) fn preparation(&self) -> IndexPreparation {
        match self {
            Self::IndexOnly(_) => IndexPreparation::Read,
            Self::WithProjection(_) => IndexPreparation::WithProjection,
        }
    }

    pub(crate) fn source(&self) -> Option<&dyn CurrentShortSourceGuard> {
        match self {
            Self::IndexOnly(source) => *source,
            Self::WithProjection(store) => store.map(|store| store.source()),
        }
    }

    pub(crate) async fn recheck(&self) -> Result<(), IndexUpdateError> {
        match self {
            Self::IndexOnly(Some(source)) => source.recheck().await?,
            Self::WithProjection(Some(store)) => store.recheck().await?,
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct IndexUpdateState<'a> {
    routine_stores: Arc<RoutineStoreState>,
    short_sources: Option<&'a [&'a dyn CurrentShortSourceGuard]>,
    addressed_source: Option<(
        &'a dyn CurrentShortSourceGuard,
        Arc<tokio::sync::OnceCell<()>>,
    )>,
}

impl IndexUpdateState<'static> {
    pub fn new(routine_stores: Arc<RoutineStoreState>) -> Self {
        Self {
            routine_stores,
            short_sources: None,
            addressed_source: None,
        }
    }
}

impl<'a> IndexUpdateState<'a> {
    /// The same update/store owner, borrowed for one admitted short request.
    /// Every affected source must have its own exact current guard.
    pub fn with_current_short_sources<'b>(
        &self,
        sources: &'b [&'b dyn CurrentShortSourceGuard],
    ) -> IndexUpdateState<'b>
    where
        'a: 'b,
    {
        IndexUpdateState {
            routine_stores: self.routine_stores.clone(),
            short_sources: Some(sources),
            addressed_source: self.addressed_source.clone(),
        }
    }

    /// Keep the original alias's sole physical source in the same
    /// borrowed update owner. It is a bound on project-wide planning,
    /// not another index, backlink cache or store.
    pub fn with_addressed_source(&self, source: &'a dyn CurrentShortSourceGuard) -> Self {
        Self {
            addressed_source: Some((source, Arc::new(tokio::sync::OnceCell::new()))),
            ..self.clone()
        }
    }

    pub(crate) fn backlink_source_in_scope(&self, project: &Path, space_id: Option<&str>) -> bool {
        self.addressed_source.as_ref().is_none_or(|(source, _)| {
            let key = source.key();
            key.project() == project
                && IndexRuntimeState::space_id_for_key(key).as_deref() == space_id
        })
    }

    pub(crate) async fn prepare_addressed_backlinks(
        &self,
        state: &IndexRuntimeState,
        project: &Path,
    ) -> Result<bool, IndexError> {
        let Some((source, prepared)) = &self.addressed_source else {
            return Ok(false);
        };
        let key = source.key();
        if key.project() != project {
            return Err(IndexError::Index(
                "Backlink planning addresses another Project".into(),
            ));
        }
        self.recheck_current_short_sources().await?;
        prepared
            .get_or_try_init(|| async {
                // Preserve the accepted scoped graph through preflight and
                // execution. Rebuilding after the old path was moved would
                // discard the exact backlinks that must be rewritten.
                let store = self
                    .hold_short_store(state, key)
                    .await
                    .map_err(|error| IndexError::Index(error.to_string()))?;
                if let Some(store) = &store {
                    store
                        .recheck()
                        .await
                        .map_err(|error| IndexError::Index(error.to_string()))?;
                }
                if self.short_sources.is_some() {
                    self.index_pool(state, key)
                        .await
                        .map_err(|error| IndexError::Index(error.to_string()))?;
                } else if state.existing_pool(key).await.is_none() {
                    return Err(IndexError::Index(
                        "The served addressed source is unavailable".into(),
                    ));
                }
                state.rebuild_source_backlinks(key).await?;
                if let Some(store) = &store {
                    store
                        .recheck()
                        .await
                        .map_err(|error| IndexError::Index(error.to_string()))?;
                }
                // Never mark the physical owner's whole graph complete.
                Ok::<(), IndexError>(())
            })
            .await?;
        self.recheck_current_short_sources().await?;
        Ok(true)
    }

    pub fn current_short_source(
        &self,
        key: &IndexKey,
        dir: &Path,
    ) -> Result<Option<&dyn CurrentShortSourceGuard>, IndexError> {
        if self
            .addressed_source
            .as_ref()
            .is_some_and(|(allowed, _)| allowed.key() != key)
        {
            return Err(IndexError::Index(
                "The update is outside the addressed source".into(),
            ));
        }
        let Some(sources) = self.short_sources else {
            return Ok(None);
        };
        let mut matching = sources
            .iter()
            .copied()
            .filter(|source| source.key() == key && source.space_dir() == dir);
        let source = matching.next().ok_or_else(|| {
            IndexError::Index("No admitted current short source for this mutation".into())
        })?;
        if matching.next().is_some() {
            return Err(IndexError::Index("Ambiguous current short source".into()));
        }
        Ok(Some(source))
    }

    pub async fn recheck_current_short_sources(&self) -> Result<(), IndexError> {
        if let Some((source, _)) = &self.addressed_source {
            source.recheck().await?;
        }
        if let Some(sources) = self.short_sources {
            for source in sources {
                if self
                    .addressed_source
                    .as_ref()
                    .is_some_and(|(addressed, _)| std::ptr::eq(*addressed, *source))
                {
                    continue;
                }
                source.recheck().await?;
            }
        }
        Ok(())
    }

    async fn hold_short_store(
        &self,
        state: &IndexRuntimeState,
        key: &IndexKey,
    ) -> Result<Option<CurrentShortRoutineStore<'_>>, IndexUpdateError> {
        if self.short_sources.is_none() {
            return Ok(None);
        }
        let dir = state.dir_for_key(key).await?;
        let source = self
            .current_short_source(key, &dir)?
            .expect("bound short source");
        Ok(Some(
            Box::pin(self.routine_stores.hold_current_short_source(source)).await?,
        ))
    }

    async fn index_pool(
        &self,
        state: &IndexRuntimeState,
        key: &IndexKey,
    ) -> Result<SqlitePool, IndexUpdateError> {
        if let Some(source) = self.current_short_source(key, &state.dir_for_key(key).await?)? {
            Ok(state.get_or_create_current_short_source(source).await?)
        } else {
            Ok(state.get_or_create(key).await?)
        }
    }

    pub async fn routines_pool(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
    ) -> Result<SqlitePool, IndexUpdateError> {
        if self.short_sources.is_some() {
            return Err(
                IndexError::Index("Current short stores require the source hold".into()).into(),
            );
        }
        let dir = index_state.dir_for_key(key).await?;
        Ok(self.routine_stores.get_or_create(key, &dir).await?)
    }

    pub async fn sync_routine_projection(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
    ) -> Result<(), IndexUpdateError> {
        let short_store = self.hold_short_store(index_state, key).await?;
        self.sync_routine_projection_inner(index_state, key, short_store.as_ref())
            .await
    }

    async fn sync_routine_projection_inner(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        short_store: Option<&CurrentShortRoutineStore<'_>>,
    ) -> Result<(), IndexUpdateError> {
        if let Some(store) = short_store {
            store.recheck().await?;
            let source = store.source();
            let space_dir = index_state.dir_for_key(key).await?;
            check_short_source(Some(source), key, &space_dir).await?;
            let index_pool = index_state
                .get_or_create_current_short_source(source)
                .await?;
            observation::reconcile_projection_from_index_checked(
                store.pool(),
                &index_pool,
                &space_dir,
                || Box::pin(async { store.recheck().await.map_err(IndexUpdateError::from) }),
            )
            .await?;
        } else {
            let index_pool = index_state.get_or_create(key).await?;
            let routines_pool = self.routines_pool(index_state, key).await?;
            let space_dir = index_state.dir_for_key(key).await?;
            observation::reconcile_projection_from_index(&routines_pool, &index_pool, &space_dir)
                .await?;
        }
        Ok(())
    }

    async fn finish_verification(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        target: ReconcileTarget<'_>,
    ) -> Result<(), IndexUpdateError> {
        if let ReconcileTarget::WithProjection(store) = target {
            self.sync_routine_projection_inner(index_state, key, store)
                .await?;
        }
        target.recheck().await?;
        index_state
            .record_verification(key, target.preparation())
            .await;
        target.recheck().await
    }

    pub async fn repair_space<E: GitDateExecutor>(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        executor: Option<&E>,
    ) -> Result<(), IndexUpdateError> {
        let short_store = self.hold_short_store(index_state, key).await?;
        Box::pin(self.repair_space_inner(
            index_state,
            key,
            executor,
            ReconcileTarget::WithProjection(short_store.as_ref()),
        ))
        .await
    }

    pub(crate) async fn repair_space_inner<E: GitDateExecutor>(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        executor: Option<&E>,
        target: ReconcileTarget<'_>,
    ) -> Result<(), IndexUpdateError> {
        let source = target.source();
        let pool = if let Some(source) = source {
            index_state
                .get_or_create_current_short_source(source)
                .await?
        } else {
            index_state.get_or_create(key).await?
        };
        let dir = index_state.dir_for_key(key).await?;
        let skip = index_state.skip_folders_for(key).await;
        let lock = index_state.reindex_lock(key).await;
        let flag = index_state.reindex_active_flag(key).await;
        let _guard = lock.lock().await;
        check_short_source(source, key, &dir).await?;
        flag.store(true, Ordering::SeqCst);
        let _flag_guard = ActiveFlagGuard(flag);
        let complete = super::reindex::full_reindex_for_target_with_source(
            executor,
            &pool,
            key.project(),
            &dir,
            &skip,
            source,
        )
        .await?;
        check_short_source(source, key, &dir).await?;
        index_state.rebuild_source_backlinks(key).await?;
        self.finish_verification(index_state, key, target).await?;
        // The request-specific observation is not detached quarantine
        // maintenance authority; an ordinary owner can do its own cleanup.
        if complete && source.is_none() {
            index_state.cleanup_reconciled_index(key, &pool).await;
        }
        Ok(())
    }

    /// Brings the open pool of `key` in line with its sources: a manifest
    /// check, repeated when another writer advanced the generation meanwhile,
    /// or a full rebuild when the pool holds no compatible snapshot. The
    /// Routine observation projection follows the applied index. Every host
    /// runs this one cycle.
    pub async fn reconcile_space<E: GitDateExecutor>(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        executor: Option<&E>,
    ) -> Result<(), IndexUpdateError> {
        // This is also called from deeply nested ordinary mutation
        // futures. Keep the shared guarded reconciliation branch boxed.
        let short_store = self.hold_short_store(index_state, key).await?;
        Box::pin(self.reconcile_space_inner(
            index_state,
            key,
            executor,
            ReconcileTarget::WithProjection(short_store.as_ref()),
        ))
        .await
    }

    pub(crate) async fn reconcile_space_inner<E: GitDateExecutor>(
        &self,
        index_state: &IndexRuntimeState,
        key: &IndexKey,
        executor: Option<&E>,
        target: ReconcileTarget<'_>,
    ) -> Result<(), IndexUpdateError> {
        let source = target.source();
        let flag = index_state.reconcile_active_flag(key).await;
        flag.store(true, Ordering::SeqCst);
        let _flag_guard = ActiveFlagGuard(flag);
        for _ in 0..RECONCILE_ATTEMPTS {
            match reconcile_pool_with_source(executor, index_state, key, source).await? {
                ReconcileOutcome::Applied => {
                    return self.finish_verification(index_state, key, target).await;
                }
                ReconcileOutcome::Retry => continue,
                ReconcileOutcome::Rebuild => {
                    return self
                        .repair_space_inner(index_state, key, executor, target)
                        .await;
                }
            }
        }
        Err(IndexError::Index(format!(
            "source manifest kept changing during reconciliation for {key:?}"
        ))
        .into())
    }
}

struct ActiveFlagGuard(Arc<AtomicBool>);

impl Drop for ActiveFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_targeted_publication_leaves_the_new_item_and_baseline_intact() {
        use crate::index::inventory::{MarkdownProjection, markdown_source_record};
        use crate::index::page_projection::build_page_with_dates;
        use crate::page::dates::SystemGitDateExecutor;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::page::test_support::scaffold_space(root, "Concurrent");
        std::fs::write(root.join("schema.yaml"), "columns: []\nviews: []\n").unwrap();
        let path = root.join("item.md");
        std::fs::write(&path, "---\ntitle: Old\n---\n").unwrap();
        let projection = MarkdownProjection::Discoverable;
        let old_page = build_page_with_dates(root, &path, None, projection).unwrap();
        let old_record = markdown_source_record(root, &path, projection).unwrap();
        std::fs::write(&path, "---\ntitle: New\n---\n").unwrap();
        let key = IndexKey::Root(root.to_path_buf());
        let index = IndexRuntimeState::default();
        let stores = Arc::new(RoutineStoreState::new());
        let updates = IndexUpdateState::new(stores.clone());
        updates
            .repair_space(&index, &key, None::<&SystemGitDateExecutor>)
            .await
            .unwrap();
        let pool = index.get_or_create(&key).await.unwrap();
        let routines = updates.routines_pool(&index, &key).await.unwrap();

        for (page, record) in [(Some(&old_page), Some(&old_record)), (None, None)] {
            let result = apply_targeted_change(
                &pool,
                &routines,
                &key,
                root,
                "item.md",
                page,
                record,
                None,
                false,
                &CollectionEventOrigin::managed(),
            )
            .await;
            assert!(matches!(
                result,
                Err(IndexUpdateError::Index(IndexError::Index(_)))
            ));
            let title = sqlx::query_scalar::<_, String>(
                "SELECT title FROM pages WHERE file_path = 'item.md'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(title, "New");
            let mut tx = routines.begin().await.unwrap();
            let snapshot = observation::read_snapshot(&mut tx, "item.md")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(snapshot.title, "New");
            tx.commit().await.unwrap();
        }
        stores.close_key(&key).await;
        index.close_key(&key).await;
    }

    #[tokio::test]
    async fn targeted_update_waits_for_a_concurrent_routine_baseline_writer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let key = IndexKey::Root(root.to_path_buf());
        let index = IndexRuntimeState::default();
        let stores = Arc::new(RoutineStoreState::new());
        let updates = IndexUpdateState::new(stores.clone());
        let index_pool = index.get_or_create(&key).await.unwrap();
        let routines = updates.routines_pool(&index, &key).await.unwrap();
        let mut writer = routines.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("DELETE FROM routine_observation_baseline")
            .execute(&mut *writer)
            .await
            .unwrap();
        let origin = CollectionEventOrigin::managed();
        let publication = apply_targeted_change(
            &index_pool,
            &routines,
            &key,
            root,
            "Tasks/README.md",
            None,
            None,
            None,
            false,
            &origin,
        );
        let (result, ()) = tokio::join!(publication, async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            writer.commit().await.unwrap();
        });
        result.unwrap();
        stores.close_key(&key).await;
        index.close_key(&key).await;
    }

    #[tokio::test]
    async fn projection_uses_the_same_open_index_and_operational_store() {
        let temp = tempfile::tempdir().unwrap();
        let key = IndexKey::Root(temp.path().to_path_buf());
        let index = IndexRuntimeState::default();
        let stores = Arc::new(RoutineStoreState::new());
        let updates = IndexUpdateState::new(stores.clone());
        let index_pool = index.get_or_create(&key).await.unwrap();
        let routines_pool = updates.routines_pool(&index, &key).await.unwrap();
        sqlx::query(
            "INSERT INTO pages (file_path, parent_path, title, created, updated, collection_root_path, in_collection, is_item_head, fields, body_preview, is_discoverable) VALUES ('tasks/item.md', 'tasks', 'Item', '2026-01-01', '2026-01-02', 'tasks', 1, 1, '{}', '', 0)",
        )
        .execute(&index_pool)
        .await
        .unwrap();
        updates.sync_routine_projection(&index, &key).await.unwrap();
        let observed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM routine_observation_baseline WHERE entry_path = 'tasks/item.md'",
        )
        .fetch_one(&routines_pool)
        .await
        .unwrap();
        assert_eq!(observed, 1);
        assert_eq!(index.pools.lock().await.physical_count(), 1);
        stores.close_key(&key).await;
        index.close_key(&key).await;
    }

    /// DF-258: a directory that left the Space without events for its
    /// sources stops serving its Pages at depth 1 and 2 to search and
    /// Collection queries; a Collection under it repairs the Space.
    #[tokio::test]
    async fn a_removed_directory_publishes_the_removal_of_its_sources() {
        use crate::collections::{engine, query::query_item_rows};
        use crate::index::search::search_by_title;
        use crate::page::dates::SystemGitDateExecutor;
        use crate::page::test_support::{scaffold_space, update_state};

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = temp.path();
        scaffold_space(root, "Test");
        for (path, content) in [
            (
                "tasks/schema.yaml",
                "columns:\n  - { name: Status, type: text }\nviews: []\n",
            ),
            ("tasks/README.md", "---\ntitle: Tasks\n---\n"),
            ("tasks/a.md", "---\ntitle: Task Alpha\n---\n"),
            ("tasks/b/README.md", "---\ntitle: Task Beta\n---\n"),
            ("tasks/b/note.md", "---\ntitle: Beta Note\n---\n"),
            ("docs/one.md", "---\ntitle: Doc One\n---\n"),
            ("docs/sub/README.md", "---\ntitle: Doc Sub\n---\n"),
            ("docs/sub/two.md", "---\ntitle: Doc Two\n---\n"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let state = IndexRuntimeState::default();
        let key = IndexKey::Root(root.to_path_buf());
        update_state()
            .repair_space(&state, &key, None::<&SystemGitDateExecutor>)
            .await
            .unwrap();
        let pool = state.get_or_create(&key).await.unwrap();
        async fn found(pool: &SqlitePool, query: &str) -> Vec<String> {
            search_by_title(pool, query, 20)
                .await
                .unwrap()
                .into_iter()
                .map(|hit| hit.path)
                .collect()
        }
        async fn items(pool: &SqlitePool, root: &Path) -> Vec<String> {
            let schema = engine::read_collection_schema(root.to_str().unwrap(), "tasks").unwrap();
            let mut paths = query_item_rows(pool, &schema, "tasks", &[], &[], None, None)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.file_path)
                .collect::<Vec<_>>();
            paths.sort();
            paths
        }
        let remove = async |relative: &str| {
            std::fs::rename(
                root.join(relative),
                outside.path().join(relative.replace('/', "-")),
            )
            .unwrap();
            let mut sources = publish_removed_directory_with_origin(
                &state,
                update_state(),
                None::<&SystemGitDateExecutor>,
                root,
                &root.join(relative),
                CollectionEventOrigin::watcher(),
            )
            .await
            .unwrap()
            .into_iter()
            .map(|source| {
                source
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect::<Vec<_>>();
            sources.sort();
            sources
        };
        assert_eq!(found(&pool, "Doc").await.len(), 3);
        assert_eq!(
            items(&pool, root).await,
            vec!["tasks/a.md", "tasks/b/README.md"]
        );

        assert_eq!(
            remove("docs").await,
            vec!["docs/one.md", "docs/sub/README.md", "docs/sub/two.md"]
        );
        assert!(found(&pool, "Doc").await.is_empty());
        assert_eq!(found(&pool, "Beta Note").await, vec!["tasks/b/note.md"]);

        assert_eq!(
            remove("tasks/b").await,
            vec!["tasks/b/README.md", "tasks/b/note.md"]
        );
        assert_eq!(items(&pool, root).await, vec!["tasks/a.md"]);
        assert!(found(&pool, "Beta").await.is_empty());
        assert_eq!(found(&pool, "Task Alpha").await, vec!["tasks/a.md"]);

        // The schema of the Collection is gone with it: the Space is repaired,
        // and its Markdown sources are still reported as removed.
        assert_eq!(remove("tasks").await, vec!["tasks/README.md", "tasks/a.md"]);
        assert!(found(&pool, "Task").await.is_empty());
        let schemas: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM knowledge_source_manifest WHERE source_kind = 'collection_schema'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(schemas, 0);
    }
}

pub async fn apply_targeted_change(
    index_pool: &SqlitePool,
    routines_pool: &SqlitePool,
    index_key: &IndexKey,
    space_dir: &Path,
    normalized: &str,
    page: Option<&IndexedPage>,
    source_record: Option<&SourceManifestRecord>,
    folded_collection: Option<&KnowledgeArtifact>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
) -> Result<(), IndexUpdateError> {
    apply_targeted_change_inner(
        index_pool,
        routines_pool,
        index_key,
        space_dir,
        normalized,
        page,
        source_record,
        folded_collection,
        current_frontmatter_diff_safe,
        origin,
        None,
    )
    .await
}

async fn apply_targeted_change_inner(
    index_pool: &SqlitePool,
    routines_pool: &SqlitePool,
    index_key: &IndexKey,
    space_dir: &Path,
    normalized: &str,
    page: Option<&IndexedPage>,
    source_record: Option<&SourceManifestRecord>,
    folded_collection: Option<&KnowledgeArtifact>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
    short_store: Option<&CurrentShortRoutineStore<'_>>,
) -> Result<(), IndexUpdateError> {
    // Both SQLite writers can wait for a different process to publish a
    // more recent source. A stale event or removal must not win that wait.
    let recheck_source = || -> Result<(), IndexError> {
        let path = space_dir.join(normalize_rel(normalized)?);
        let current = current_markdown_projection(space_dir, &path)?
            .map(|projection| {
                super::inventory::markdown_source_record(space_dir, &path, projection)
            })
            .transpose()?;
        match (source_record, current) {
            (None, None) => Ok(()),
            (Some(expected), Some(actual))
                if expected.fingerprint == actual.fingerprint
                    && expected.size_bytes == actual.size_bytes
                    && expected.modified_ns == actual.modified_ns =>
            {
                Ok(())
            }
            _ => Err(IndexError::Index(format!(
                "source changed during targeted publication: {normalized}"
            ))),
        }
    };
    let current = page
        .map(|page| observation::snapshot_from_item(space_dir, page))
        .transpose()?
        .flatten();
    // Read the baseline only after acquiring the writer. Upgrading a read
    // snapshot can fail immediately when the watcher is replacing it.
    let mut routines_transaction = routines_pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    recheck_source()?;
    let previous = observation::read_snapshot(&mut routines_transaction, &normalized).await?;
    let collection_path = current
        .as_ref()
        .map(|page| page.collection_path.as_str())
        .or_else(|| previous.as_ref().map(|page| page.collection_path.as_str()));
    let automatic_authority = match collection_path {
        Some(collection_path) => {
            match crate::routines::authority::read_key(
                space_dir,
                &ResolvedRoutineOwner::indexed_collection_identity(index_key, collection_path),
            ) {
                Ok(enabled) => enabled,
                Err(error) => {
                    tracing::warn!(
                        collection_path = %collection_path,
                        "routine Collection authority read failed closed: {error}"
                    );
                    false
                }
            }
        }
        None => false,
    };
    if automatic_authority {
        observation::queue_collection_events(
            &mut routines_transaction,
            space_dir,
            previous.as_ref(),
            current.as_ref(),
            current_frontmatter_diff_safe,
            origin,
        )
        .await?;
    }
    observation::write_snapshot(&mut routines_transaction, &normalized, current.as_ref()).await?;
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    routines_transaction.commit().await?;

    let mut transaction = index_pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    recheck_source()?;
    let mut knowledge_changed = false;
    if let Some(page) = page {
        super::rows::upsert_page(&mut *transaction, page).await?;
        if let Some(artifact) = page.knowledge.as_ref() {
            knowledge_changed |=
                super::knowledge_rows::upsert_artifact(&mut transaction, artifact).await?;
        } else if let Some(artifact) = folded_collection {
            knowledge_changed |=
                super::knowledge_rows::delete_artifact(&mut transaction, &normalized).await?;
            knowledge_changed |=
                super::knowledge_rows::upsert_artifact(&mut transaction, artifact).await?;
        } else {
            knowledge_changed |=
                super::knowledge_rows::delete_artifact(&mut transaction, &normalized).await?;
        }
    } else {
        sqlx::query("DELETE FROM pages WHERE file_path = ?")
            .bind(&normalized)
            .execute(&mut *transaction)
            .await?;
        knowledge_changed |=
            super::knowledge_rows::delete_artifact(&mut transaction, &normalized).await?;
        if let Some(artifact) = folded_collection {
            knowledge_changed |=
                super::knowledge_rows::upsert_artifact(&mut transaction, artifact).await?;
        } else if Path::new(&normalized)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("readme.md"))
            && let Some(parent) = Path::new(&normalized)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
        {
            knowledge_changed |= super::knowledge_rows::delete_artifact(
                &mut transaction,
                &parent.to_string_lossy().replace('\\', "/"),
            )
            .await?;
        }
    }
    let manifest_changed = super::manifest::reconcile_source_record(
        &mut transaction,
        &normalized,
        "markdown",
        source_record,
    )
    .await?;
    let manifest_exists: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_manifest WHERE singleton = 1)")
            .fetch_one(&mut *transaction)
            .await?;
    if manifest_exists == 0 {
        super::knowledge_rows::refresh_manifest_preserving_diagnostics(&mut transaction).await?;
    }
    let skipped_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge_source_manifest WHERE diagnostic_code IS NOT NULL",
    )
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query("UPDATE knowledge_manifest SET skipped_count = ? WHERE singleton = 1")
        .bind(skipped_count)
        .execute(&mut *transaction)
        .await?;
    super::manifest::advance_generation(
        &mut transaction,
        knowledge_changed,
        manifest_changed || knowledge_changed,
    )
    .await?;
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    transaction.commit().await?;
    Ok(())
}

pub async fn refresh_agent_context_projection(
    state: &IndexRuntimeState,
    space_dir: &Path,
) -> Result<(), IndexError> {
    let key = state
        .key_for_space_dir(space_dir)
        .await
        .unwrap_or_else(|| IndexKey::Root(space_dir.to_path_buf()));
    let keys = if matches!(&key, IndexKey::Root(_)) {
        state.keys_for_project(key.project()).await
    } else {
        vec![key]
    };
    for key in keys {
        let Some(pool) = state.existing_pool(&key).await else {
            continue;
        };
        let target_dir = state.dir_for_key(&key).await?;
        let lock = state.reindex_lock(&key).await;
        let _guard = lock.lock().await;
        let projected = crate::agent_context::projection::target_knowledge_projection(
            key.project(),
            &target_dir,
        )
        .await?;
        let artifacts = projected
            .iter()
            .filter(|artifact| artifact.owner_scope == "current")
            .map(crate::index::knowledge_artifact::build_agent_artifact)
            .collect::<Vec<_>>();
        let applicability = projected
            .iter()
            .filter(|artifact| artifact.is_effectively_applicable())
            .map(crate::index::knowledge_artifact::build_agent_applicability)
            .collect::<Vec<_>>();
        let previous_manifest = crate::index::manifest::read_source_manifest(&pool).await?;
        let mut current_manifest = previous_manifest
            .iter()
            .filter(|record| record.source_kind != "agent_context")
            .cloned()
            .collect::<Vec<_>>();
        current_manifest.extend(artifacts.iter().map(|artifact| {
            crate::index::manifest::SourceManifestRecord::agent_context(
                artifact.source_path.clone(),
                artifact.content_hash.clone(),
                artifact
                    .fragments
                    .iter()
                    .map(|fragment| fragment.text.len())
                    .sum(),
            )
        }));
        let mut transaction = pool.begin().await?;
        let knowledge_changed = crate::index::knowledge_rows::replace_agent_context(
            &mut transaction,
            &artifacts,
            &applicability,
        )
        .await?;
        let manifest_changed = crate::index::manifest::reconcile_source_manifest(
            &mut transaction,
            &previous_manifest,
            &current_manifest,
        )
        .await?;
        crate::index::manifest::advance_generation(
            &mut transaction,
            knowledge_changed,
            manifest_changed || knowledge_changed,
        )
        .await?;
        transaction.commit().await?;
    }
    Ok(())
}

pub async fn rebase_collection_schema_manifest(
    pool: &SqlitePool,
    old_root: &str,
    new_root: &str,
) -> Result<(), IndexUpdateError> {
    rebase_collection_schema_manifest_inner(pool, old_root, new_root, None).await
}

async fn rebase_collection_schema_manifest_inner(
    pool: &SqlitePool,
    old_root: &str,
    new_root: &str,
    short_store: Option<&CurrentShortRoutineStore<'_>>,
) -> Result<(), IndexUpdateError> {
    let old_root =
        crate::git::path::normalize_repo_relative(old_root, crate::git::path::RootMode::Reject)
            .map_err(IndexError::from)?;
    let new_root =
        crate::git::path::normalize_repo_relative(new_root, crate::git::path::RootMode::Reject)
            .map_err(IndexError::from)?;
    let old_prefix = format!("{old_root}/");
    let new_prefix = format!("{new_root}/");
    let mut transaction = if short_store.is_some() {
        pool.begin_with("BEGIN IMMEDIATE").await?
    } else {
        pool.begin().await?
    };
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    let paths = sqlx::query_scalar::<_, String>(
        "SELECT source_path FROM knowledge_source_manifest WHERE source_kind = 'collection_schema'",
    )
    .fetch_all(&mut *transaction)
    .await?;
    let mut changed = false;
    for old_path in paths {
        let Some(remainder) = old_path.strip_prefix(&old_prefix) else {
            continue;
        };
        let new_path = format!("{new_prefix}{remainder}");
        changed |= sqlx::query(
            "UPDATE knowledge_source_manifest SET source_path = ? WHERE source_path = ? AND source_kind = 'collection_schema'",
        )
        .bind(new_path)
        .bind(old_path)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            > 0;
    }
    crate::index::manifest::advance_generation(&mut transaction, false, changed).await?;
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Publish one managed source path: Routine observation and the owning index
/// pool first, then the runtime backlink registry.
pub async fn publish_managed_path<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project: &Path,
    abs_path: &Path,
) -> Result<(), IndexUpdateError> {
    publish_path_with_origin(
        state,
        updates,
        git_dates,
        project,
        abs_path,
        CollectionEventOrigin::managed(),
    )
    .await
}

pub async fn publish_path_with_origin<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project: &Path,
    abs_path: &Path,
    origin: CollectionEventOrigin,
) -> Result<(), IndexUpdateError> {
    // The same publication owner is reached from deeply nested structural
    // and import transactions. Keep the guarded SQLite work off their stack.
    Box::pin(update_path_with_origin(
        state, updates, git_dates, project, abs_path, origin,
    ))
    .await?;
    let (key, relative) = state.resolve(project, abs_path).await?;
    let dir = state.dir_for_key(&key).await?;
    let source = updates.current_short_source(&key, &dir)?;
    check_short_source(source, &key, &dir).await?;
    let space_id = IndexRuntimeState::space_id_for_key(&key);
    if abs_path.is_file() {
        state
            .update_file_backlinks(project, space_id.as_deref(), &relative)
            .await?;
    } else {
        state
            .remove_file_backlinks(project, space_id.as_deref(), &relative)
            .await?;
    }
    check_short_source(source, &key, &dir).await?;
    Ok(())
}

/// Publish a directory that left the disk without events for its sources,
/// such as one moved out of the Space: each indexed Markdown source under it
/// is published like its own removal. A Collection schema under it repairs
/// the Space, as the removal of that schema does. Returns the absolute paths
/// of those Markdown sources, so a host reports their removal as it does for
/// a directory removed file by file.
pub async fn publish_removed_directory_with_origin<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project: &Path,
    abs_dir: &Path,
    origin: CollectionEventOrigin,
) -> Result<Vec<PathBuf>, IndexUpdateError> {
    let (key, rel_dir) = state.resolve(project, abs_dir).await?;
    let prefix = format!("{}/", normalize_rel(&rel_dir)?);
    let pool = updates.index_pool(state, &key).await?;
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM pages WHERE substr(file_path, 1, length(?1)) = ?1 \
         UNION SELECT source_path FROM knowledge_source_manifest \
         WHERE source_kind = 'markdown' AND substr(source_path, 1, length(?1)) = ?1",
    )
    .bind(&prefix)
    .fetch_all(&pool)
    .await?;
    let dir = state.dir_for_key(&key).await?;
    let sources: Vec<PathBuf> = sources.into_iter().map(|source| dir.join(source)).collect();
    let removes_collection: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_source_manifest \
         WHERE source_kind = 'collection_schema' AND substr(source_path, 1, length(?1)) = ?1)",
    )
    .bind(&prefix)
    .fetch_one(&pool)
    .await?;
    if removes_collection {
        updates.repair_space(state, &key, git_dates).await?;
        return Ok(sources);
    }
    for source in &sources {
        publish_path_with_origin(state, updates, git_dates, project, source, origin.clone())
            .await?;
    }
    Ok(sources)
}

/// Incrementally update the index for a single absolute path.
///
/// Resolves the path to its owning pool, then upserts or deletes relative to
/// the owning space's root.
///
/// - If the file no longer exists on disk → delete the row.
/// - If the file exists but isn't a markdown file → also delete (e.g. user
///   renamed `foo.md` → `foo.txt`, leaving a stale row).
/// - Otherwise → upsert.
pub async fn update_path_with_origin<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project: &Path,
    abs_path: &Path,
    origin: CollectionEventOrigin,
) -> Result<(), IndexUpdateError> {
    let (key, rel_path) = state.resolve(project, abs_path).await?;
    let dir = state.dir_for_key(&key).await?;
    let short_store = updates.hold_short_store(state, &key).await?;
    let pool = updates.index_pool(state, &key).await?;
    let routines_pool = match &short_store {
        Some(store) => store.pool().clone(),
        None => updates.routines_pool(state, &key).await?,
    };
    let short_store = short_store.as_ref();

    let normalized = normalize_rel(&rel_path)?;
    let abs = dir.join(&normalized);

    // Serialize against `full_reindex` for the same pool. Without this, an
    // UPSERT can land between full_reindex's FS walk and its DELETE-then-INSERT
    // transaction, where it is silently overwritten (Stage 3.5 Phase 5 §5.3).
    let lock = state.reindex_lock(&key).await;
    let _guard = lock.lock().await;
    if let Some(store) = short_store {
        store.recheck().await?;
    }

    let remove = || {
        Box::pin(apply_targeted_source_change_inner(
            &pool,
            &routines_pool,
            &key,
            &dir,
            &normalized,
            None,
            None,
            false,
            &origin,
            short_store,
        ))
    };
    let Some(projection) = current_markdown_projection(&dir, &abs)? else {
        return remove().await;
    };
    let source_record = super::inventory::markdown_source_record(&dir, &abs, projection)?;
    if source_record.diagnostic_code.is_some() {
        return Box::pin(apply_targeted_source_change_inner(
            &pool,
            &routines_pool,
            &key,
            &dir,
            &normalized,
            None,
            Some(source_record),
            false,
            &origin,
            short_store,
        ))
        .await;
    }
    let date_overrides = match git_dates {
        Some(executor) => {
            crate::page::dates::derive_date_overrides(
                executor,
                &dir,
                std::slice::from_ref(&normalized),
            )
            .await
        }
        None => Default::default(),
    };
    let page = super::page_projection::build_page_with_dates(
        &dir,
        &abs,
        date_overrides.get(&normalized),
        projection,
    )?;
    let frontmatter_valid = markdown_frontmatter_diff_safe(&abs);
    Box::pin(apply_targeted_source_change_inner(
        &pool,
        &routines_pool,
        &key,
        &dir,
        &normalized,
        Some(&page),
        Some(source_record),
        frontmatter_valid,
        &origin,
        short_store,
    ))
    .await
}

fn current_markdown_projection(
    dir: &Path,
    abs: &Path,
) -> Result<Option<super::inventory::MarkdownProjection>, IndexError> {
    let metadata = match std::fs::symlink_metadata(abs) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    ensure_inside_space(dir, abs)?;
    if !abs
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        return Ok(None);
    }
    let policy = crate::content_tree::policy::TreeIgnorePolicy::from_space_root(dir);
    super::inventory::markdown_projection(dir, abs, &policy)
}

/// Apply one source change with its manifest record and folded Collection
/// artifact; Routine observation precedes the index transaction.
pub async fn apply_targeted_source_change(
    index_pool: &SqlitePool,
    routines_pool: &SqlitePool,
    index_key: &IndexKey,
    space_dir: &Path,
    rel_path: &str,
    page: Option<&IndexedPage>,
    source_projection: Option<super::inventory::MarkdownProjection>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
) -> Result<(), IndexUpdateError> {
    let normalized = normalize_rel(rel_path)?;
    let source_path = space_dir.join(&normalized);
    let source_record = if let Some(projection) = source_projection
        && source_path.is_file()
        && source_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        Some(super::inventory::markdown_source_record(
            space_dir,
            &source_path,
            projection,
        )?)
    } else {
        None
    };
    Box::pin(apply_targeted_source_change_inner(
        index_pool,
        routines_pool,
        index_key,
        space_dir,
        &normalized,
        page,
        source_record,
        current_frontmatter_diff_safe,
        origin,
        None,
    ))
    .await
}

async fn apply_targeted_source_change_inner(
    index_pool: &SqlitePool,
    routines_pool: &SqlitePool,
    index_key: &IndexKey,
    space_dir: &Path,
    normalized: &str,
    page: Option<&IndexedPage>,
    mut source_record: Option<SourceManifestRecord>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
    short_store: Option<&CurrentShortRoutineStore<'_>>,
) -> Result<(), IndexUpdateError> {
    if let Some(store) = short_store {
        store.recheck().await?;
    }
    if let (Some(record), Some(page)) = (source_record.as_mut(), page) {
        record.diagnostic_code = page.source_diagnostic.clone();
    }
    let folded_collection =
        super::knowledge_artifact::folded_collection_artifact(space_dir, normalized);
    apply_targeted_change_inner(
        index_pool,
        routines_pool,
        index_key,
        space_dir,
        normalized,
        page,
        source_record.as_ref(),
        folded_collection.as_ref(),
        current_frontmatter_diff_safe,
        origin,
        short_store,
    )
    .await
}

fn normalize_rel(path: &str) -> Result<String, IndexError> {
    Ok(crate::git::path::normalize_repo_relative(
        path,
        crate::git::path::RootMode::Reject,
    )?)
}

/// Verify that an absolute path resolves inside the space root, guarding
/// against `..` traversal in user-supplied relative paths. If either side
/// fails to canonicalize, the check is skipped — the caller is expected to
/// have already established that `abs_path` exists, and a non-canonicalizable
/// `space_dir` means we have bigger problems.
fn ensure_inside_space(space_dir: &Path, abs_path: &Path) -> Result<(), IndexError> {
    let (Ok(canon_abs), Ok(canon_root)) = (abs_path.canonicalize(), space_dir.canonicalize())
    else {
        return Ok(());
    };
    if !canon_abs.starts_with(&canon_root) {
        return Err(IndexError::Index(format!(
            "path escapes space root: {}",
            abs_path.display()
        )));
    }
    Ok(())
}

pub fn markdown_frontmatter_diff_safe(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    if matches!(
        crate::page::frontmatter::parse_status(&raw),
        crate::page::frontmatter::ParseStatus::Malformed { .. }
    ) {
        tracing::warn!(
            "collection event field diff skipped for malformed frontmatter: {}",
            path.display()
        );
        return false;
    }
    true
}

/// Rebase Collection schema manifest rows of the pool that owns `space_dir`
/// after a Collection root moved, then refresh the Routine projection.
pub async fn rebase_space_collection_schema_manifest(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    space_dir: &Path,
    old_root: &str,
    new_root: &str,
) -> Result<(), IndexUpdateError> {
    let key = state
        .key_for_space_dir(space_dir)
        .await
        .unwrap_or_else(|| IndexKey::Root(space_dir.to_path_buf()));
    let short_store = updates.hold_short_store(state, &key).await?;
    let pool = updates.index_pool(state, &key).await?;
    let lock = state.reindex_lock(&key).await;
    let _guard = lock.lock().await;
    rebase_collection_schema_manifest_inner(&pool, old_root, new_root, short_store.as_ref())
        .await?;
    updates
        .sync_routine_projection_inner(state, &key, short_store.as_ref())
        .await?;
    Ok(())
}

/// Full repair of the pool that owns `space`; failures are logged.
pub async fn repair_space_dir<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    space: &str,
) {
    let key = state
        .key_for_space_dir(Path::new(space))
        .await
        .unwrap_or_else(|| IndexKey::Root(std::path::PathBuf::from(space)));
    tracing::info!(
        event = "index.reindex.repair",
        space,
        key = ?key,
        "running full index repair reindex"
    );
    if let Err(error) = updates.repair_space(state, &key, git_dates).await {
        tracing::warn!("index repair reindex failed for {:?}: {error}", key);
    }
}

/// Publish managed paths in the Project runtime. Without a Project, or when a
/// targeted update fails, the owning Space pool is repaired instead. Returns
/// the targeted update errors.
pub async fn publish_paths_or_repair<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project_path: Option<&str>,
    space: &str,
    paths: Vec<std::path::PathBuf>,
    context: &str,
) -> Vec<String> {
    let Some(project) = project_path.filter(|path| !path.is_empty()) else {
        repair_space_dir(state, updates, git_dates, space).await;
        return Vec::new();
    };
    let mut errors = Vec::new();
    for path in paths {
        if let Err(error) =
            publish_managed_path(state, updates, git_dates, Path::new(project), &path).await
        {
            tracing::warn!(
                "{context}: targeted index update failed for {}: {error}",
                path.display()
            );
            errors.push(error.to_string());
        }
    }
    if !errors.is_empty() {
        repair_space_dir(state, updates, git_dates, space).await;
    }
    errors
}

/// Publish every Markdown source under `rel_root`; on a walk or targeted
/// update failure the owning Space pool is repaired instead.
pub async fn publish_tree_or_repair<E: GitDateExecutor>(
    state: &IndexRuntimeState,
    updates: &IndexUpdateState<'_>,
    git_dates: Option<&E>,
    project_path: Option<&str>,
    space: &str,
    rel_root: &str,
    context: &str,
) {
    let root = Path::new(space);
    let paths = match crate::content_tree::collect_markdown_paths(
        root,
        &root.join(rel_root),
        &crate::content_tree::policy::TreeIgnorePolicy::from_space_root(root),
    ) {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!("{context}: collect markdown paths failed for {rel_root}: {error}");
            repair_space_dir(state, updates, git_dates, space).await;
            return;
        }
    };
    let _ = publish_paths_or_repair(
        state,
        updates,
        git_dates,
        project_path,
        space,
        paths,
        context,
    )
    .await;
}
