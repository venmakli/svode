use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::Mutex;

use super::{RoutineStoreError, authority, storage};
use crate::index::{IndexKey, db};

#[derive(Default)]
pub struct RoutineStoreState {
    pools: Mutex<HashMap<IndexKey, CachedRoutinePool>>,
    open_locks: Mutex<HashMap<IndexKey, Arc<Mutex<()>>>>,
}

#[derive(Clone)]
struct CachedRoutinePool {
    pool: SqlitePool,
    // File incarnation evidence retained by the existing pool owner. This
    // is not a project/Space Folder identity or a second ownership lock.
    verified_file: Option<DatabaseIncarnation>,
}

/// A mutable database's incarnation, not a content fingerprint. Never
/// open or close an extra descriptor to a live SQLite file just to observe
/// identity: on Unix that can release the process's POSIX file locks.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DatabaseIncarnation {
    device: u64,
    inode: u64,
    created: Option<std::time::SystemTime>,
}

fn observe_database_file(space_dir: &Path) -> Option<DatabaseIncarnation> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(storage::database_path(space_dir)).ok()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return None;
        }
        Some(DatabaseIncarnation {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = space_dir;
        None
    }
}

fn verified_file_after_open(
    before: Option<DatabaseIncarnation>,
    space_dir: &Path,
) -> Option<DatabaseIncarnation> {
    let before = before?;
    (observe_database_file(space_dir) == Some(before)).then_some(before)
}

fn unavailable_file() -> RoutineStoreError {
    RoutineStoreError::General("Cannot verify the physical Routines database of this pool".into())
}

impl RoutineStoreState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_or_create(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        if let Some(pool) = self
            .pools
            .lock()
            .await
            .get(key)
            .cloned()
            .filter(|entry| !entry.pool.is_closed())
        {
            return Ok(pool.pool);
        }
        let lock = {
            let mut locks = self.open_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if let Some(pool) = self
            .pools
            .lock()
            .await
            .get(key)
            .cloned()
            .filter(|entry| !entry.pool.is_closed())
        {
            return Ok(pool.pool);
        }
        self.pools.lock().await.remove(key);
        let before = observe_database_file(space_dir);
        let previously_created = authority::storage_was_created(space_dir)?;
        let outcome =
            storage::open_pool(&storage::database_path(space_dir), previously_created).await?;
        if let Some(evidence) = outcome.recovery {
            if let Err(error) = authority::record_recovery(space_dir, evidence) {
                db::close_pool(&outcome.pool).await;
                return Err(error);
            }
        } else if !previously_created && let Err(error) = authority::mark_storage_ready(space_dir) {
            db::close_pool(&outcome.pool).await;
            return Err(error);
        }
        let mut pools = self.pools.lock().await;
        if let Some(existing) = pools.get(key) {
            db::close_pool(&outcome.pool).await;
            return Ok(existing.pool.clone());
        }
        pools.insert(
            key.clone(),
            CachedRoutinePool {
                pool: outcome.pool.clone(),
                verified_file: verified_file_after_open(before, space_dir),
            },
        );
        Ok(outcome.pool)
    }

    /// Reconnect a lifecycle sink to the current operational store without
    /// creating or recovering storage outside the shared per-owner lock.
    pub async fn reopen_current(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.reopen_current_inner(key, space_dir, false).await
    }

    /// Recovery must not trust a cached connection opened against a different
    /// file that later moved/reappeared at the registered Space path. Keep
    /// the same single pool owner and refuse unknown/stale evidence without
    /// closing live readers or constructing a competing pool.
    pub async fn reopen_current_verified(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.reopen_current_inner(key, space_dir, true).await
    }

    async fn reopen_current_inner(
        &self,
        key: &IndexKey,
        space_dir: &Path,
        verify_file: bool,
    ) -> Result<SqlitePool, RoutineStoreError> {
        let lock = {
            let mut locks = self.open_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if let Some(pool) = self
            .pools
            .lock()
            .await
            .get(key)
            .cloned()
            .filter(|entry| !entry.pool.is_closed())
        {
            if verify_file
                && (pool.verified_file.is_none()
                    || observe_database_file(space_dir) != pool.verified_file)
            {
                return Err(unavailable_file());
            }
            return Ok(pool.pool);
        }
        self.pools.lock().await.remove(key);
        let before = observe_database_file(space_dir);
        if verify_file && before.is_none() {
            return Err(unavailable_file());
        }
        let pool = storage::reopen_current_pool(&storage::database_path(space_dir)).await?;
        let verified_file = verified_file_after_open(before, space_dir);
        if verify_file && verified_file.is_none() {
            db::close_pool(&pool).await;
            return Err(unavailable_file());
        }
        self.pools.lock().await.insert(
            key.clone(),
            CachedRoutinePool {
                pool: pool.clone(),
                verified_file,
            },
        );
        Ok(pool)
    }

    pub async fn owner_paths(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Vec<String>, RoutineStoreError> {
        let pool = self.get_or_create(key, space_dir).await?;
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT owner_path FROM routine_owner_roots ORDER BY owner_path",
        )
        .fetch_all(&pool)
        .await?)
    }

    pub async fn close_key(&self, key: &IndexKey) {
        let lock = {
            let mut locks = self.open_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if let Some(pool) = self.pools.lock().await.remove(key) {
            tracing::info!(?key, "closing routines pool");
            db::close_pool(&pool.pool).await;
        }
    }

    pub async fn close_project(&self, project: &Path) {
        let mut keys = self
            .pools
            .lock()
            .await
            .keys()
            .filter(|key| key.project() == project)
            .cloned()
            .collect::<HashSet<_>>();
        keys.extend(
            self.open_locks
                .lock()
                .await
                .keys()
                .filter(|key| key.project() == project)
                .cloned(),
        );
        for key in keys {
            self.close_key(&key).await;
        }
    }

    pub async fn reconcile_project(
        &self,
        index_state: &crate::index::state::IndexRuntimeState,
        project: &Path,
    ) -> Result<(), super::service::RoutineServiceError> {
        let desired = index_state
            .keys_for_project(project)
            .await
            .into_iter()
            .collect::<HashSet<_>>();
        let stale = self
            .open_keys_for_project(project)
            .await
            .into_iter()
            .filter(|key| !desired.contains(key))
            .collect::<Vec<_>>();
        for key in stale {
            self.close_key(&key).await;
        }
        for key in desired {
            let dir = index_state.dir_for_key(&key).await?;
            self.get_or_create(&key, &dir).await?;
        }
        Ok(())
    }

    pub async fn close_all(&self) {
        let keys = self
            .open_locks
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            self.close_key(&key).await;
        }
    }

    pub async fn open_keys_for_project(&self, project: &Path) -> Vec<IndexKey> {
        self.pools
            .lock()
            .await
            .keys()
            .filter(|key| key.project() == project)
            .cloned()
            .collect()
    }
}
