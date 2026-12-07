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
/// identity on Unix: that can release the process's POSIX file locks.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(not(windows))]
struct DatabaseIncarnation {
    device: u64,
    inode: u64,
    created: Option<std::time::SystemTime>,
}

#[cfg(not(windows))]
impl DatabaseIncarnation {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        (metadata.is_file() && metadata.nlink() == 1).then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        })
    }
}

/// Windows file-incarnation evidence only, not proof that a filesystem is
/// local or supported. Prepared execution still requires the accepting
/// host's verified physical project lease and filesystem applicability.
#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct DatabaseIncarnation {
    volume: u64,
    file_id: [u8; 16],
    created: u64,
}

#[cfg(windows)]
impl DatabaseIncarnation {
    fn from_file(file: &std::fs::File) -> Result<Self, RoutineStoreError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_INFO, FILE_TYPE_DISK, FileIdInfo,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
        };

        let handle = file.as_raw_handle();
        let mut metadata = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and both outputs have their
        // native layouts; the queries do not read or lock database contents.
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return Err(unavailable_file());
        }
        if unsafe { GetFileInformationByHandle(handle, &mut metadata) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if metadata.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE)
            != 0
            || metadata.nNumberOfLinks != 1
        {
            return Err(unavailable_file());
        }
        let created = (u64::from(metadata.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(metadata.ftCreationTime.dwLowDateTime);
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the handle remains live, and FileIdInfo selects exactly
        // the initialized FILE_ID_INFO buffer of the provided size.
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        if id.FileId.Identifier == [0; 16] || id.VolumeSerialNumber == 0 || created == 0 {
            return Err(unavailable_file());
        }
        Ok(Self {
            volume: id.VolumeSerialNumber,
            file_id: id.FileId.Identifier,
            created,
        })
    }

    fn inspect(path: &Path) -> Result<Option<Self>, RoutineStoreError> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Foundation::ERROR_FILE_NOT_FOUND,
            Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            },
        };

        // Attribute-only access, permit SQLite readers/writers and never
        // follow a final reparse point. Opening a directory is permitted so
        // its actual kind can be refused, rather than mistaken for absence.
        match std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => Self::from_file(&file).map(Some),
            Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// Unlike a passive cached-pool observation, initialization must
/// distinguish actual absence from a link or unreadable evidence.
fn inspect_database_file(
    space_dir: &Path,
) -> Result<Option<DatabaseIncarnation>, RoutineStoreError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        match std::fs::symlink_metadata(storage::database_path(space_dir)) {
            Ok(metadata) => DatabaseIncarnation::from_metadata(&metadata)
                .map(Some)
                .ok_or_else(unavailable_file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(windows)]
    {
        verify_storage_directory(space_dir)?;
        DatabaseIncarnation::inspect(&storage::database_path(space_dir))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = space_dir;
        Err(unavailable_file())
    }
}

fn observe_database_file(space_dir: &Path) -> Option<DatabaseIncarnation> {
    inspect_database_file(space_dir).ok().flatten()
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

fn verify_storage_directory(space_dir: &Path) -> Result<(), RoutineStoreError> {
    let metadata = std::fs::symlink_metadata(space_dir.join(".svode"))?;
    if !metadata.is_dir() {
        return Err(unavailable_file());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unavailable_file());
        }
    }
    Ok(())
}

/// Check the actual local evidence paths before opening SQLite for a
/// prepared admission. A missing marker is meaningful only when its
/// pathname is absent, not a dangling link or an inaccessible location.
fn verify_initialization_paths(space_dir: &Path) -> Result<(), RoutineStoreError> {
    verify_storage_directory(space_dir)?;
    let path = space_dir.join(".svode").join("local.json");
    #[cfg(windows)]
    {
        DatabaseIncarnation::inspect(&path).map(|_| ())
    }
    #[cfg(not(windows))]
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let valid = DatabaseIncarnation::from_metadata(&metadata).is_some();
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let valid = metadata.is_file();
            if valid {
                Ok(())
            } else {
                Err(unavailable_file())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Never initialize a new database over leftover SQLite recovery files.
/// Their presence means the absent main file is not a proven unused store.
fn require_absent_sidecars(space_dir: &Path) -> Result<(), RoutineStoreError> {
    let path = storage::database_path(space_dir);
    let name = path.file_name().ok_or_else(unavailable_file)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = name.to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(path.with_file_name(sidecar)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(unavailable_file()),
        }
    }
    Ok(())
}

/// Reserve the one new file exclusively and record its incarnation
/// before opening any SQLite connection. The creation descriptor is
/// closed *before* SQLite touches the file, never beside live readers.
fn reserve_initial_database(space_dir: &Path) -> Result<DatabaseIncarnation, RoutineStoreError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(storage::database_path(space_dir))?;
        let identity =
            DatabaseIncarnation::from_metadata(&file.metadata()?).ok_or_else(unavailable_file)?;
        drop(file);
        Ok(identity)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(storage::database_path(space_dir))?;
        let identity = DatabaseIncarnation::from_file(&file)?;
        drop(file);
        Ok(identity)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = space_dir;
        Err(unavailable_file())
    }
}

fn require_same_incarnation(
    space_dir: &Path,
    expected: DatabaseIncarnation,
) -> Result<(), RoutineStoreError> {
    if observe_database_file(space_dir) != Some(expected) {
        return Err(unavailable_file());
    }
    Ok(())
}

async fn create_verified_initial_pool(
    space_dir: &Path,
) -> Result<(SqlitePool, DatabaseIncarnation), RoutineStoreError> {
    verify_initialization_paths(space_dir)?;
    authority::require_unused_storage(space_dir)?;
    require_absent_sidecars(space_dir)?;
    let identity = reserve_initial_database(space_dir)?;
    verify_initialization_paths(space_dir)?;
    require_same_incarnation(space_dir, identity)?;
    require_absent_sidecars(space_dir)?;
    authority::require_unused_storage(space_dir)?;
    // A reappeared/missing file must never be implicitly created by
    // SQLite. Check the reserved incarnation again before schema changes.
    let pool = storage::open_reserved_pool(&storage::database_path(space_dir)).await?;
    let initialized = async {
        verify_initialization_paths(space_dir)?;
        require_same_incarnation(space_dir, identity)?;
        authority::require_unused_storage(space_dir)?;
        storage::initialize_schema(&pool).await?;
        require_same_incarnation(space_dir, identity)?;
        verify_initialization_paths(space_dir)?;
        authority::mark_initial_storage_ready(space_dir)?;
        require_same_incarnation(space_dir, identity)?;
        Ok::<(), RoutineStoreError>(())
    }
    .await;
    if let Err(error) = initialized {
        // This unpublished candidate may no longer correspond to the
        // pathname. Close only its owned handles; do not probe, delete,
        // quarantine or reopen whichever file is there now.
        pool.close().await;
        return Err(error);
    }
    Ok((pool, identity))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReopenPolicy {
    Current,
    VerifiedCurrent,
    PrepareVerifiedInitial,
}

impl ReopenPolicy {
    fn verify_file(self) -> bool {
        self != Self::Current
    }

    fn prepare_initial(self) -> bool {
        self == Self::PrepareVerifiedInitial
    }
}

/// A valid cold database with no legacy storage-generation marker needs
/// the ordinary marker before it can become an admitted execution store.
/// Do not give permission to a new writer or clear a recovery decision.
fn mark_existing_storage_ready(space_dir: &Path) -> Result<(), RoutineStoreError> {
    verify_initialization_paths(space_dir)?;
    if !authority::storage_was_created(space_dir)? {
        authority::mark_storage_ready(space_dir)?;
    }
    Ok(())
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
        self.reopen_current_inner(key, space_dir, ReopenPolicy::Current)
            .await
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
        self.reopen_current_inner(key, space_dir, ReopenPolicy::VerifiedCurrent)
            .await
    }

    /// Opt-in preparation of the verified operational store for an
    /// accepting runtime holding the exact physical project lease. It may
    /// reserve a never-initialized database, but cannot recreate a lost or
    /// corrupt store, replace a live unverified pool, or admit any work.
    /// The ordinary reader/writer and recovery paths remain unchanged.
    pub async fn prepare_verified_initial(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.reopen_current_inner(key, space_dir, ReopenPolicy::PrepareVerifiedInitial)
            .await
    }

    async fn reopen_current_inner(
        &self,
        key: &IndexKey,
        space_dir: &Path,
        policy: ReopenPolicy,
    ) -> Result<SqlitePool, RoutineStoreError> {
        let lock = {
            let mut locks = self.open_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let verify_file = policy.verify_file();
        if policy.prepare_initial() {
            verify_initialization_paths(space_dir)?;
            // A malformed/unreadable local owner record must fail before
            // opening or changing even an existing cold database.
            authority::storage_was_created(space_dir)?;
        }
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
            if policy.prepare_initial() {
                mark_existing_storage_ready(space_dir)?;
                require_same_incarnation(
                    space_dir,
                    pool.verified_file.ok_or_else(unavailable_file)?,
                )?;
            }
            return Ok(pool.pool);
        }
        self.pools.lock().await.remove(key);
        let before = if policy.prepare_initial() {
            inspect_database_file(space_dir)?
        } else {
            observe_database_file(space_dir)
        };
        let (pool, verified_file) = if policy.prepare_initial() && before.is_none() {
            let (pool, identity) = create_verified_initial_pool(space_dir).await?;
            (pool, Some(identity))
        } else {
            if verify_file && before.is_none() {
                return Err(unavailable_file());
            }
            if policy.prepare_initial() {
                require_same_incarnation(space_dir, before.ok_or_else(unavailable_file)?)?;
            }
            let pool = storage::reopen_current_pool(&storage::database_path(space_dir)).await?;
            let verified_file = verified_file_after_open(before, space_dir);
            if verify_file && verified_file.is_none() {
                if policy.prepare_initial() {
                    pool.close().await;
                } else {
                    db::close_pool(&pool).await;
                }
                return Err(unavailable_file());
            }
            if policy.prepare_initial() {
                let result = mark_existing_storage_ready(space_dir).and_then(|()| {
                    require_same_incarnation(space_dir, verified_file.ok_or_else(unavailable_file)?)
                });
                if let Err(error) = result {
                    pool.close().await;
                    return Err(error);
                }
            }
            (pool, verified_file)
        };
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

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod prepared_tests {
    use super::*;
    use std::fs;
    use std::io::ErrorKind;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::time::Duration;

    fn fixture() -> (tempfile::TempDir, IndexKey) {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".svode")).unwrap();
        let key = IndexKey::Root(root.path().to_path_buf());
        (root, key)
    }

    async fn schema_version(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT version FROM schema_version")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn verified_fresh_initialization_publishes_one_pool_and_reuses_it_with_live_readers() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        assert!(inspect_database_file(root.path()).unwrap().is_none());
        let (first, second) = tokio::join!(
            store.prepare_verified_initial(&key, root.path()),
            store.prepare_verified_initial(&key, root.path()),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(schema_version(&first).await, 1);
        assert_eq!(schema_version(&second).await, 1);
        assert!(authority::storage_was_created(root.path()).unwrap());
        assert!(!authority::recovery_required(root.path()).unwrap());
        assert!(!authority::read_key(root.path(), "root").unwrap());
        #[cfg(unix)]
        {
            let metadata = fs::symlink_metadata(storage::database_path(root.path())).unwrap();
            assert_eq!(metadata.nlink(), 1);
            assert_eq!(metadata.mode() & 0o077, 0);
        }
        let observed = inspect_database_file(root.path()).unwrap().unwrap();
        assert!(store.pools.lock().await.get(&key).unwrap().verified_file == Some(observed));

        let mut held = first.acquire().await.unwrap();
        let verified = tokio::time::timeout(
            Duration::from_secs(2),
            store.reopen_current_verified(&key, root.path()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!first.is_closed() && !second.is_closed() && !verified.is_closed());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *held)
                .await
                .unwrap(),
            1
        );
        drop(held);
        store.close_key(&key).await;
        // Closing the single cached owner closes every acquired clone.
        assert!(first.is_closed() && second.is_closed() && verified.is_closed());
    }

    #[tokio::test]
    async fn preparation_never_retrofits_or_closes_a_live_unverified_ordinary_pool() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let ordinary = store.get_or_create(&key, root.path()).await.unwrap();
        assert!(
            store
                .pools
                .lock()
                .await
                .get(&key)
                .unwrap()
                .verified_file
                .is_none()
        );
        let mut connection = ordinary.acquire().await.unwrap();
        let before = fs::read(root.path().join(".svode/local.json")).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                store.prepare_verified_initial(&key, root.path()),
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(!ordinary.is_closed());
        assert!(
            store
                .pools
                .lock()
                .await
                .get(&key)
                .unwrap()
                .verified_file
                .is_none()
        );
        assert_eq!(
            fs::read(root.path().join(".svode/local.json")).unwrap(),
            before
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *connection)
                .await
                .unwrap(),
            1
        );
        drop(connection);
        store.close_key(&key).await;
    }

    #[tokio::test]
    async fn verified_existing_file_is_reopened_and_marked_without_using_a_second_pool_owner() {
        let (root, key) = fixture();
        let original = storage::open_pool(&storage::database_path(root.path()), false)
            .await
            .unwrap()
            .pool;
        // A valid existing DB from an older reader may have no authority
        // marker; retain its contents and establish the ordinary marker.
        sqlx::query("INSERT INTO routine_owner_roots(owner_path) VALUES ('existing')")
            .execute(&original)
            .await
            .unwrap();
        db::close_pool(&original).await;
        assert!(!authority::storage_was_created(root.path()).unwrap());

        let store = RoutineStoreState::new();
        let local = root.path().join(".svode/local.json");
        let path = storage::database_path(root.path());
        let original_bytes = fs::read(&path).unwrap();
        fs::write(&local, "{invalid").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&local).unwrap(), "{invalid");
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        fs::remove_file(local).unwrap();

        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        assert!(authority::storage_was_created(root.path()).unwrap());
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT owner_path FROM routine_owner_roots")
                .fetch_one(&pool)
                .await
                .unwrap(),
            "existing"
        );
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_refuses_a_replaced_cached_file_and_never_closes_the_original_pool() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let mut reader = pool.acquire().await.unwrap();
        let path = storage::database_path(root.path());
        let parked = path.with_extension("parked");
        fs::rename(&path, &parked).unwrap();
        fs::copy(&parked, &path).unwrap();
        let replacement = fs::read(&path).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                store.prepare_verified_initial(&key, root.path()),
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(!pool.is_closed());
        assert_eq!(fs::read(&path).unwrap(), replacement);
        fs::rename(&parked, &path).unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *reader)
                .await
                .unwrap(),
            1
        );
        drop(reader);
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_attribute_observation_does_not_disturb_a_live_sqlite_writer() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let before = inspect_database_file(root.path()).unwrap().unwrap();
        let mut writer = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO routine_owner_roots(owner_path) VALUES ('writing')")
            .execute(&mut *writer)
            .await
            .unwrap();

        // Attribute queries share the database's content handles and do
        // not acquire byte-range locks or retain a second serving owner.
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        assert!(require_same_incarnation(root.path(), before).is_ok());
        assert_eq!(schema_version(&verified).await, 1);
        writer.commit().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT owner_path FROM routine_owner_roots")
                .fetch_one(&verified)
                .await
                .unwrap(),
            "writing"
        );
        assert!(require_same_incarnation(root.path(), before).is_ok());
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stale_incarnation_refuses_cached_pool_without_closing_it() {
        let (root, key) = fixture();
        let path = storage::database_path(root.path());
        let stale = reserve_initial_database(root.path()).unwrap();
        // Preserve the former file to ensure the replacement really has
        // a distinct Windows file identity (not merely different bytes).
        fs::rename(&path, path.with_extension("retained")).unwrap();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let current = inspect_database_file(root.path()).unwrap().unwrap();
        assert!(current != stale);
        // SQLite's Win32 VFS does not grant delete sharing on ordinary
        // connections. Test the retained stale witness policy independently
        // of that OS protection, using the actual earlier file identity.
        store
            .pools
            .lock()
            .await
            .get_mut(&key)
            .unwrap()
            .verified_file = Some(stale);
        let mut reader = pool.acquire().await.unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(
            store
                .reopen_current_verified(&key, root.path())
                .await
                .is_err()
        );
        assert!(!pool.is_closed());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *reader)
                .await
                .unwrap(),
            1
        );
        drop(reader);
        assert!(require_same_incarnation(root.path(), current).is_ok());
        store
            .pools
            .lock()
            .await
            .get_mut(&key)
            .unwrap()
            .verified_file = Some(current);
        assert!(
            store
                .reopen_current_verified(&key, root.path())
                .await
                .is_ok()
        );
        store.close_key(&key).await;
        assert!(pool.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_refuses_database_directory_and_hard_linked_authority_marker() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        fs::create_dir(&path).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();

        let outside = root.path().join("other-local.json");
        fs::write(&outside, "{}").unwrap();
        let marker = root.path().join(".svode/local.json");
        fs::hard_link(&outside, &marker).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "{}");
        assert!(!path.exists());
        assert!(store.pools.lock().await.is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires native Windows symlink creation capability for the temporary reparse fixtures"]
    async fn windows_refuses_reparse_evidence_without_following_targets() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        let outside = root.path().join("outside");
        // A dangling link is not proven absence; a valid link is not an
        // ordinary single-link regular file at the registered path.
        symlink_file(&outside, &path).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(!outside.exists());
        fs::write(&outside, "independent").unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        fs::remove_file(&path).unwrap();

        let marker = root.path().join(".svode/local.json");
        symlink_file(&outside, &marker).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        assert!(!path.exists());
        fs::remove_file(&marker).unwrap();

        let outside_dir = root.path().join("other-storage");
        fs::create_dir(&outside_dir).unwrap();
        let local_storage = root.path().join(".svode");
        fs::remove_dir(&local_storage).unwrap();
        symlink_dir(&outside_dir, &local_storage).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());
        fs::remove_dir(&local_storage).unwrap();
        assert!(store.pools.lock().await.is_empty());
    }

    #[tokio::test]
    async fn preparation_refuses_lost_or_corrupt_prior_storage_and_preserves_authority() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        authority::mark_storage_ready(root.path()).unwrap();
        authority::set_key(root.path(), "root", true).unwrap();
        let config = root.path().join(".svode/local.json");
        let before = fs::read(&config).unwrap();
        let path = storage::database_path(root.path());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(!path.exists());
        assert_eq!(fs::read(&config).unwrap(), before);
        fs::write(&path, "not a SQLite database").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a SQLite database");
        assert_eq!(fs::read(&config).unwrap(), before);
        assert!(authority::read_key(root.path(), "root").unwrap());
        assert!(store.pools.lock().await.is_empty());
        assert!(
            !fs::read_dir(root.path().join(".svode"))
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("routines.db.corrupt-"))
        );
    }

    #[tokio::test]
    async fn preparation_refuses_orphan_sidecars_links_and_unknown_local_evidence() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = path.with_file_name(format!("routines.db{suffix}"));
            fs::write(&sidecar, "retained").unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&sidecar).unwrap(), "retained");
            assert!(!path.exists());
            fs::remove_file(sidecar).unwrap();
        }
        assert!(!authority::storage_was_created(root.path()).unwrap());
        let outside = root.path().join("outside");
        #[cfg(unix)]
        {
            symlink(&outside, &path).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_link(&path).unwrap(), outside);
            assert!(!outside.exists());
            fs::remove_file(&path).unwrap();
        }
        fs::write(&outside, "independent").unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        fs::remove_file(&path).unwrap();

        let local = root.path().join(".svode/local.json");
        fs::write(&local, "{invalid").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&local).unwrap(), "{invalid");
        assert!(!path.exists());
        fs::remove_file(&local).unwrap();
        #[cfg(unix)]
        {
            let absent = root.path().join("absent-config");
            symlink(&absent, &local).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_link(&local).unwrap(), absent);
            assert!(!path.exists() && !absent.exists());
            fs::remove_file(&local).unwrap();
            let outside_dir = root.path().join("other-storage");
            fs::create_dir(&outside_dir).unwrap();
            fs::remove_dir(root.path().join(".svode")).unwrap();
            symlink(&outside_dir, root.path().join(".svode")).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());
        }
        assert!(store.pools.lock().await.is_empty());
    }

    #[test]
    fn exclusive_reservation_and_incarnation_check_refuse_path_reappearance_or_replacement() {
        let (root, _) = fixture();
        let path = storage::database_path(root.path());
        assert!(inspect_database_file(root.path()).unwrap().is_none());
        fs::write(&path, "reappeared").unwrap();
        assert!(matches!(
            reserve_initial_database(root.path()),
            Err(RoutineStoreError::Io(error)) if error.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "reappeared");
        fs::remove_file(&path).unwrap();

        let identity = reserve_initial_database(root.path()).unwrap();
        assert!(require_same_incarnation(root.path(), identity).is_ok());
        let parked = path.with_extension("parked");
        fs::rename(&path, &parked).unwrap();
        fs::write(&path, "replacement").unwrap();
        assert!(require_same_incarnation(root.path(), identity).is_err());
        assert!(fs::read(&parked).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[test]
    fn initial_marker_recheck_preserves_newly_recorded_recovery_evidence() {
        let (root, _) = fixture();
        // The initial absence observation cannot authorize clearing a
        // recovery marker created before file initialization completes.
        authority::require_unused_storage(root.path()).unwrap();
        authority::record_recovery(
            root.path(),
            storage::RecoveryEvidence {
                reason: "missing",
                quarantine_files: vec!["retained".into()],
            },
        )
        .unwrap();
        let config = root.path().join(".svode/local.json");
        let before = fs::read(&config).unwrap();
        assert!(authority::mark_initial_storage_ready(root.path()).is_err());
        assert_eq!(fs::read(&config).unwrap(), before);
        assert!(authority::recovery_required(root.path()).unwrap());
    }
}
