use crate::index::manifest::{
    SourceManifestRecord, advance_generation, read_generation, read_source_manifest,
    reconcile_source_manifest,
};
use crate::index::page_projection::build_page_with_dates;
use crate::index::rows::upsert_page;
use crate::index::state::IndexRuntimeState;
use crate::index::{CurrentShortSourceGuard, IndexError, IndexKey, check_short_source};
use crate::page::dates::{GitDateExecutor, derive_date_overrides};
use std::collections::{BTreeMap, HashMap};

pub use crate::index::inventory::MAX_INDEXED_MARKDOWN_BYTES;

/// Bound inventory refresh when other writers keep publishing changes.
pub(super) const RECONCILE_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Applied,
    Retry,
    Rebuild,
}

pub async fn reconcile_pool<E: GitDateExecutor>(
    executor: Option<&E>,
    state: &IndexRuntimeState,
    key: &IndexKey,
) -> Result<ReconcileOutcome, IndexError> {
    reconcile_pool_with_source(executor, state, key, None).await
}

pub(super) async fn reconcile_pool_with_source<E: GitDateExecutor>(
    executor: Option<&E>,
    state: &IndexRuntimeState,
    key: &IndexKey,
    source: Option<&dyn CurrentShortSourceGuard>,
) -> Result<ReconcileOutcome, IndexError> {
    let Some(pool) = state.existing_pool(key).await else {
        return Ok(ReconcileOutcome::Rebuild);
    };
    let Some(start_generation) = read_generation(&pool).await? else {
        return Ok(ReconcileOutcome::Rebuild);
    };
    let previous = read_source_manifest(&pool).await?;
    let dir = state.dir_for_key(key).await?;
    let skip = state.skip_folders_for(key).await;
    check_short_source(source, key, &dir).await?;
    let inventory_dir = dir.clone();
    let inventory = tokio::task::spawn_blocking(move || {
        crate::index::inventory::collect_reindex_inventory(&inventory_dir, &skip)
    })
    .await
    .map_err(|error| IndexError::Index(format!("source inventory task failed: {error}")))??;
    check_short_source(source, key, &dir).await?;

    if inventory.scan_failure_count > 0 {
        let lock = state.reindex_lock(key).await;
        let _guard = lock.lock().await;
        check_short_source(source, key, &dir).await?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        check_short_source(source, key, &dir).await?;
        if read_generation(&mut *tx).await? != Some(start_generation) {
            tx.rollback().await?;
            return Ok(ReconcileOutcome::Retry);
        }
        sqlx::query("UPDATE knowledge_manifest SET failure_count = ? WHERE singleton = 1")
            .bind(inventory.scan_failure_count as i64)
            .execute(&mut *tx)
            .await?;
        check_short_source(source, key, &dir).await?;
        tx.commit().await?;
        check_short_source(source, key, &dir).await?;
        return Ok(ReconcileOutcome::Applied);
    }

    if records_changed_for_kind(&previous, &inventory.source_manifest, "collection_schema") {
        return Ok(ReconcileOutcome::Rebuild);
    }

    let markdown_projections = inventory
        .markdown_sources
        .iter()
        .filter_map(|source| {
            crate::git::path::repo_relative_from_base(
                &dir,
                &source.path,
                crate::git::path::RootMode::Reject,
            )
            .ok()
            .map(|path| (path, source.projection))
        })
        .collect::<HashMap<_, _>>();
    let projected =
        crate::agent_context::projection::target_knowledge_projection(key.project(), &dir).await?;
    let agent_artifacts = projected
        .iter()
        .filter(|artifact| artifact.owner_scope == "current")
        .map(crate::index::knowledge_artifact::build_agent_artifact)
        .collect::<Vec<_>>();
    let applicability = projected
        .iter()
        .filter(|artifact| artifact.is_effectively_applicable())
        .map(crate::index::knowledge_artifact::build_agent_applicability)
        .collect::<Vec<_>>();
    let mut current = inventory.source_manifest;
    current.extend(agent_artifacts.iter().map(|artifact| {
        SourceManifestRecord::agent_context(
            artifact.source_path.clone(),
            artifact.content_hash.clone(),
            artifact
                .fragments
                .iter()
                .map(|fragment| fragment.text.len())
                .sum(),
        )
    }));
    current.sort_by(|left, right| {
        left.source_kind
            .cmp(&right.source_kind)
            .then_with(|| left.source_path.cmp(&right.source_path))
    });

    let previous_markdown = by_path(&previous, "markdown");
    let current_markdown = by_path(&current, "markdown");
    let deleted_paths = previous_markdown
        .keys()
        .filter(|path| !current_markdown.contains_key(*path))
        .cloned()
        .collect::<Vec<_>>();
    let mut changed_records = current_markdown
        .iter()
        .filter(|(path, record)| {
            !previous_markdown
                .get(*path)
                .is_some_and(|previous| previous.equivalent(record))
        })
        .map(|(_, record)| (*record).clone())
        .collect::<Vec<_>>();

    let lock = state.reindex_lock(key).await;
    let _guard = lock.lock().await;
    check_short_source(source, key, &dir).await?;
    if read_generation(&pool).await? != Some(start_generation) {
        return Ok(ReconcileOutcome::Retry);
    }

    let changed_paths = changed_records
        .iter()
        .filter(|record| record.diagnostic_code.is_none())
        .map(|record| record.source_path.clone())
        .collect::<Vec<_>>();
    let date_overrides = match executor {
        Some(executor) => derive_date_overrides(executor, &dir, &changed_paths).await,
        None => Default::default(),
    };
    check_short_source(source, key, &dir).await?;
    let mut built_pages = HashMap::new();
    for record in &mut changed_records {
        tokio::task::yield_now().await;
        if record.diagnostic_code.is_some() {
            continue;
        }
        let path = dir.join(&record.source_path);
        let Some(projection) = markdown_projections.get(&record.source_path).copied() else {
            tracing::warn!(
                "reconciliation projection missing for {}",
                record.source_path
            );
            record.diagnostic_code = Some("projection_unavailable".to_string());
            continue;
        };
        match build_page_with_dates(
            &dir,
            &path,
            date_overrides.get(&record.source_path),
            projection,
        ) {
            Ok(page) => {
                record.diagnostic_code = page.source_diagnostic.clone();
                built_pages.insert(record.source_path.clone(), page);
            }
            Err(error) => {
                tracing::warn!(
                    "reconciliation could not parse {}: {error}",
                    record.source_path
                );
                record.diagnostic_code = Some("unreadable_source".to_string());
            }
        }
    }
    let changed_diagnostics = changed_records
        .iter()
        .map(|record| (record.source_path.as_str(), record.diagnostic_code.clone()))
        .collect::<HashMap<_, _>>();
    for record in &mut current {
        if record.source_kind == "markdown" {
            if let Some(diagnostic) = changed_diagnostics.get(record.source_path.as_str()) {
                record.diagnostic_code = diagnostic.clone();
            }
        }
    }

    check_short_source(source, key, &dir).await?;
    // The local reindex lock cannot serialize a watcher in another process.
    // Compare the inventory with the generation under the actual write lock.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    check_short_source(source, key, &dir).await?;
    if read_generation(&mut *tx).await? != Some(start_generation) {
        tx.rollback().await?;
        return Ok(ReconcileOutcome::Retry);
    }
    let mut knowledge_changed = false;
    for path in &deleted_paths {
        sqlx::query("DELETE FROM pages WHERE file_path = ?")
            .bind(path)
            .execute(&mut *tx)
            .await?;
        knowledge_changed |= crate::index::knowledge_rows::delete_artifact(&mut tx, path).await?;
    }
    for record in &changed_records {
        let Some(page) = built_pages.get(&record.source_path) else {
            sqlx::query("DELETE FROM pages WHERE file_path = ?")
                .bind(&record.source_path)
                .execute(&mut *tx)
                .await?;
            knowledge_changed |=
                crate::index::knowledge_rows::delete_artifact(&mut tx, &record.source_path).await?;
            continue;
        };
        upsert_page(&mut *tx, page).await?;
        if let Some(artifact) = page.knowledge.as_ref() {
            knowledge_changed |=
                crate::index::knowledge_rows::upsert_artifact(&mut tx, artifact).await?;
        } else if let Some(artifact) =
            crate::index::knowledge_artifact::folded_collection_artifact(&dir, &record.source_path)
        {
            knowledge_changed |=
                crate::index::knowledge_rows::delete_artifact(&mut tx, &record.source_path).await?;
            knowledge_changed |=
                crate::index::knowledge_rows::upsert_artifact(&mut tx, &artifact).await?;
        } else {
            knowledge_changed |=
                crate::index::knowledge_rows::delete_artifact(&mut tx, &record.source_path).await?;
        }
    }
    knowledge_changed |= crate::index::knowledge_rows::replace_agent_context(
        &mut tx,
        &agent_artifacts,
        &applicability,
    )
    .await?;
    let source_manifest_changed = reconcile_source_manifest(&mut tx, &previous, &current).await?;
    let previous_failure_count: i64 =
        sqlx::query_scalar("SELECT failure_count FROM knowledge_manifest WHERE singleton = 1")
            .fetch_one(&mut *tx)
            .await?;
    if knowledge_changed || source_manifest_changed || previous_failure_count != 0 {
        crate::index::knowledge_rows::refresh_manifest_preserving_diagnostics(&mut tx).await?;
        let skipped_count = current
            .iter()
            .filter(|record| record.diagnostic_code.is_some())
            .count() as i64;
        sqlx::query(
            "UPDATE knowledge_manifest SET skipped_count = ?, failure_count = 0 WHERE singleton = 1",
        )
        .bind(skipped_count)
        .execute(&mut *tx)
        .await?;
    }
    advance_generation(
        &mut tx,
        knowledge_changed,
        source_manifest_changed || knowledge_changed,
    )
    .await?;
    check_short_source(source, key, &dir).await?;
    tx.commit().await?;
    check_short_source(source, key, &dir).await?;
    if source.is_none() {
        state.cleanup_reconciled_index(key, &pool).await;
    }
    Ok(ReconcileOutcome::Applied)
}

fn by_path<'a>(
    records: &'a [SourceManifestRecord],
    source_kind: &str,
) -> BTreeMap<String, &'a SourceManifestRecord> {
    records
        .iter()
        .filter(|record| record.source_kind == source_kind)
        .map(|record| (record.source_path.clone(), record))
        .collect()
}

pub fn records_changed_for_kind(
    previous: &[SourceManifestRecord],
    current: &[SourceManifestRecord],
    source_kind: &str,
) -> bool {
    let previous = by_path(previous, source_kind);
    let current = by_path(current, source_kind);
    previous.len() != current.len()
        || current.iter().any(|(path, record)| {
            !previous
                .get(path)
                .is_some_and(|previous| previous.equivalent(record))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::dates::{GitDateOutput, SystemGitDateExecutor};

    // A watcher in another process does not share the in-memory reindex lock.
    // Publish its change during date resolution, after the inventory was read.
    struct ConcurrentWriter(sqlx::SqlitePool);

    impl GitDateExecutor for ConcurrentWriter {
        async fn exec(&self, dir: &std::path::Path, _: &[&str]) -> Option<GitDateOutput> {
            let late = dir.join("late.md");
            if late.exists() {
                return None;
            }
            std::fs::write(late, "# Concurrent change").unwrap();
            sqlx::query("UPDATE knowledge_manifest SET generation = generation + 1")
                .execute(&self.0)
                .await
                .unwrap();
            None
        }

        fn command_line_cost(&self, _: &[&str]) -> usize {
            0
        }
    }

    #[tokio::test]
    async fn rebuild_recollects_the_inventory_if_a_concurrent_writer_advanced_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::page::test_support::scaffold_space(root, "Concurrent");
        let path = root.join(".svode/index.db");
        let pool = crate::index::open_prepared_pool(&path).await.unwrap();
        crate::index::reindex::full_reindex(None::<&SystemGitDateExecutor>, &pool, root, &[])
            .await
            .unwrap();
        let writer = ConcurrentWriter(crate::index::open_prepared_pool(&path).await.unwrap());
        crate::index::reindex::full_reindex(Some(&writer), &pool, root, &[])
            .await
            .unwrap();
        let count =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pages WHERE file_path = 'late.md'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
        writer.0.close().await;
        pool.close().await;
    }

    #[tokio::test]
    async fn reconcile_rechecks_generation_at_publication_after_an_external_writer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::page::test_support::scaffold_space(root, "Concurrent");
        let state = IndexRuntimeState::default();
        let key = IndexKey::Root(root.to_path_buf());
        let pool = state.get_or_create(&key).await.unwrap();
        crate::index::reindex::full_reindex(None::<&SystemGitDateExecutor>, &pool, root, &[])
            .await
            .unwrap();
        let other = crate::index::open_prepared_pool(&root.join(".svode/index.db"))
            .await
            .unwrap();
        let writer = ConcurrentWriter(other);
        std::fs::write(root.join("next.md"), "# Next").unwrap();
        let result = reconcile_pool(Some(&writer), &state, &key).await.unwrap();
        assert_eq!(result, ReconcileOutcome::Retry);
        let count = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pages WHERE file_path = 'next.md'")
                .fetch_one(&pool)
        };
        assert_eq!(count().await.unwrap(), 0);
        assert_eq!(
            reconcile_pool(None::<&SystemGitDateExecutor>, &state, &key)
                .await
                .unwrap(),
            ReconcileOutcome::Applied
        );
        assert_eq!(count().await.unwrap(), 1);
        writer.0.close().await;
        state.close_key(&key).await;
    }
}
