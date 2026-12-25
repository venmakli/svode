//! Runtime session of one explicitly selected Project.
//!
//! A session is bound to one Project before its first operation and never
//! switches. Binding reads the portable config into the Space cache and
//! opens nothing else: index pools, Routine stores and the Git runtime are
//! opened by the operations that need them and live until [`close`].
//!
//! Without a watcher, an index-backed read first brings its pools in line
//! with the files: the first read of a pool runs the reconciliation cycle
//! (a full rebuild for a cold or replaced index), and a later read runs it
//! again once the last completed check is older than a short window.
//! Concurrent reads of one pool wait for the check in progress instead of
//! starting another.
//!
//! [`close`]: ProjectSession::close

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::{Mutex, OnceCell};

use crate::actors::resolver::ActorCatalogState;
use crate::git::GitError;
use crate::git::access::{RepositoryAccessSnapshot, RepositoryAccessState};
use crate::git::state::GitRuntime;
use crate::index::freshness::{IndexFreshness, IndexPreparation, IndexUnavailable};
use crate::index::resolver::ProjectSpacesCache;
use crate::index::state::IndexRuntimeState;
use crate::index::update::{IndexUpdateState, ReconcileTarget};
use crate::index::{CurrentShortSourceGuard, IndexKey};
use crate::page::PageSourceError;
use crate::page::nonce::WriteNonceRegistry;
use crate::routines::store_state::RoutineStoreState;

/// Age after which a completed check of a pool no longer answers a read
/// without checking the files again. Not a public contract.
const INDEX_RECHECK_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Project(#[from] PageSourceError),
    #[error("the runtime session serves project {bound}, not {requested}")]
    OtherProject { bound: String, requested: String },
}

/// Service handles of an already composed placement. A protected short
/// session owns only its index; it must not create another operational
/// Routine, Git, access, nonce or actor owner.
#[derive(Clone)]
pub struct SharedProjectSessionServices {
    pub git: Arc<GitRuntime>,
    pub access: Arc<RepositoryAccessState>,
    pub nonces: Arc<WriteNonceRegistry>,
    pub actors: Arc<ActorCatalogState>,
    pub access_store: PathBuf,
}

impl SharedProjectSessionServices {
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.git, &other.git)
            && Arc::ptr_eq(&self.access, &other.access)
            && Arc::ptr_eq(&self.nonces, &other.nonces)
            && Arc::ptr_eq(&self.actors, &other.actors)
            && self.access_store == other.access_store
    }
}

pub struct ProjectSession {
    project: OnceCell<PathBuf>,
    index: IndexRuntimeState,
    updates: IndexUpdateState<'static>,
    routines: Arc<RoutineStoreState>,
    nonces: Arc<WriteNonceRegistry>,
    actors: Arc<ActorCatalogState>,
    git: OnceLock<Arc<GitRuntime>>,
    access: Arc<RepositoryAccessState>,
    // Only standalone/default sessions own their Routine cache. The
    // placement closes its shared protected cache at its own boundary.
    owns_routines: bool,
    access_store: Option<PathBuf>,
    index_checks: Mutex<HashMap<IndexKey, Arc<Mutex<()>>>>,
}

impl Default for ProjectSession {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectSession {
    /// Unbound session; constructing it touches no file or process.
    pub fn new() -> Self {
        Self::with_own_store(RoutineStoreState::new())
    }

    pub fn standalone() -> Self {
        Self::with_own_store(RoutineStoreState::for_standalone())
    }

    pub fn require_existing_standalone_routine_store(&self) {
        self.routines.require_existing_standalone_store();
    }

    fn with_own_store(routines: RoutineStoreState) -> Self {
        let routines = Arc::new(routines);
        Self {
            project: OnceCell::new(),
            index: IndexRuntimeState::default(),
            updates: IndexUpdateState::new(routines.clone()),
            routines,
            nonces: Arc::new(WriteNonceRegistry::new()),
            actors: Arc::new(ActorCatalogState::new()),
            git: OnceLock::new(),
            access: Arc::new(RepositoryAccessState::new()),
            owns_routines: true,
            access_store: None,
            index_checks: Mutex::new(HashMap::new()),
        }
    }

    /// Unbound, short-owned index over the placement's exact operational
    /// owners. Constructing it neither opens a project nor creates a pool.
    pub fn with_shared_services(
        routines: Arc<RoutineStoreState>,
        services: SharedProjectSessionServices,
    ) -> Self {
        Self {
            project: OnceCell::new(),
            index: IndexRuntimeState::default(),
            updates: IndexUpdateState::new(routines.clone()),
            routines,
            nonces: services.nonces,
            actors: services.actors,
            git: OnceLock::from(services.git),
            access: services.access,
            owns_routines: false,
            access_store: Some(services.access_store),
            index_checks: Mutex::new(HashMap::new()),
        }
    }

    pub fn shares_services(
        &self,
        routines: &Arc<RoutineStoreState>,
        services: &SharedProjectSessionServices,
    ) -> bool {
        !self.owns_routines
            && Arc::ptr_eq(&self.routines, routines)
            && self
                .git
                .get()
                .is_some_and(|git| Arc::ptr_eq(git, &services.git))
            && Arc::ptr_eq(&self.access, &services.access)
            && Arc::ptr_eq(&self.nonces, &services.nonces)
            && Arc::ptr_eq(&self.actors, &services.actors)
            && self.access_store.as_ref() == Some(&services.access_store)
    }

    /// Binds the session to `project` on first use, reading its portable
    /// config into the Space cache. Later calls for the same Project are
    /// free; another Project is refused.
    pub async fn open_project(&self, project: &Path) -> Result<&Path, SessionError> {
        let requested = std::fs::canonicalize(project).map_err(|error| {
            PageSourceError::InvalidPath(format!("Project {}: {error}", project.display()))
        })?;
        let bound = self
            .project
            .get_or_try_init(|| async {
                let cache = ProjectSpacesCache::from_project(&requested)?;
                self.index.replace_project_cache(&requested, cache).await;
                Ok::<_, PageSourceError>(requested.clone())
            })
            .await?;
        if *bound != requested {
            return Err(SessionError::OtherProject {
                bound: bound.display().to_string(),
                requested: requested.display().to_string(),
            });
        }
        Ok(bound)
    }

    /// Bound Project, if any.
    pub fn project(&self) -> Option<&Path> {
        self.project.get().map(PathBuf::as_path)
    }

    pub fn index(&self) -> &IndexRuntimeState {
        &self.index
    }

    pub fn index_updates(&self) -> &IndexUpdateState<'static> {
        &self.updates
    }

    pub fn routine_stores(&self) -> &RoutineStoreState {
        &self.routines
    }

    pub fn nonces(&self) -> &WriteNonceRegistry {
        &self.nonces
    }

    pub fn actors(&self) -> &ActorCatalogState {
        &self.actors
    }

    /// Git runtime of the session; the Git CLI is detected on first use.
    pub fn git(&self) -> &GitRuntime {
        self.git.get_or_init(|| Arc::new(GitRuntime::new()))
    }

    /// Prepares the pools of `keys` for an index-backed read and reports
    /// their freshness. A pool whose last completed check is older than the
    /// recheck window is opened if needed and reconciled with its sources;
    /// a pool that cannot be prepared makes the read unavailable.
    pub async fn prepare_index(
        &self,
        keys: &[IndexKey],
    ) -> Result<IndexFreshness, IndexUnavailable> {
        self.prepare_keys(keys, ReconcileTarget::IndexOnly(None))
            .await
    }

    async fn prepare_keys(
        &self,
        keys: &[IndexKey],
        target: ReconcileTarget<'_>,
    ) -> Result<IndexFreshness, IndexUnavailable> {
        let mut failures = Vec::new();
        for key in keys {
            let gate = self.index_check_gate(key).await;
            let _check = gate.lock().await;
            if let Err(error) = self.check_index(key, target).await {
                failures.push(IndexUnavailable::failed(key, error));
            }
        }
        if !failures.is_empty() {
            return Err(IndexUnavailable::new(failures));
        }
        self.index.freshness(keys).await
    }

    /// Rebuild the index of a project opened only for Search.
    pub async fn repair_index_for_read(
        &self,
        key: &IndexKey,
    ) -> Result<(), crate::index::update::IndexUpdateError> {
        let gate = self.index_check_gate(key).await;
        let _check = gate.lock().await;
        Box::pin(self.updates.repair_space_inner(
            &self.index,
            key,
            self.git().cli().ok(),
            ReconcileTarget::IndexOnly(None),
        ))
        .await
    }

    /// The original source authorizes this observation. Mutations and
    /// Routine tools also hold the shared store through verification.
    pub async fn prepare_current_short_source(
        &self,
        source: &dyn CurrentShortSourceGuard,
        preparation: IndexPreparation,
    ) -> Result<IndexFreshness, IndexUnavailable> {
        let key = source.key();
        let failed = |error: &dyn std::fmt::Display| {
            IndexUnavailable::new(vec![IndexUnavailable::failed(key, error)])
        };
        if self.owns_routines || self.project() != Some(key.project()) {
            return Err(failed(&"Current short owner changed"));
        }
        source.recheck().await.map_err(|error| failed(&error))?;
        let gate = self.index_check_gate(key).await;
        let _check = gate.lock().await;
        let store;
        let target = match preparation {
            IndexPreparation::Read => ReconcileTarget::IndexOnly(Some(source)),
            IndexPreparation::WithProjection => {
                store = Box::pin(self.routines.hold_current_short_source(source))
                    .await
                    .map_err(|error| failed(&error))?;
                ReconcileTarget::WithProjection(Some(&store))
            }
        };
        self.check_index(key, target)
            .await
            .map_err(|error| failed(&error))?;
        let freshness = self.index.freshness(std::slice::from_ref(key)).await?;
        target.recheck().await.map_err(|error| failed(&error))?;
        Ok(freshness)
    }

    async fn index_check_gate(&self, key: &IndexKey) -> Arc<Mutex<()>> {
        self.index_checks
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .clone()
    }

    async fn check_index(
        &self,
        key: &IndexKey,
        target: ReconcileTarget<'_>,
    ) -> Result<(), crate::index::update::IndexUpdateError> {
        if matches!(target, ReconcileTarget::WithProjection(None))
            && self.routines.standalone_requires_existing_store()
        {
            self.updates.routines_pool(&self.index, key).await?;
        }
        let source = target.source();
        if let Some(source) = source {
            self.index
                .get_or_create_current_short_source(source)
                .await?;
        }
        // Without a watcher, an external edit can follow even a recent
        // projection check. Only reads may reuse that observation.
        if matches!(target, ReconcileTarget::IndexOnly(_))
            && self.index.verified_within(key, INDEX_RECHECK_WINDOW).await
        {
            return target.recheck().await;
        }
        if source.is_none() {
            self.index.get_or_create(key).await?;
        }
        Box::pin(self.updates.reconcile_space_inner(
            &self.index,
            key,
            self.git().cli().ok(),
            target,
        ))
        .await
    }

    /// Brings the pools a managed mutation publishes into in line with the
    /// files before its source phase, like an index-backed read. Without a
    /// watcher the Routine observation baseline is the one of the last
    /// check, so changes made meanwhile by other programs would otherwise be
    /// reported as events of this mutation, and an item never observed as
    /// created. Reconcile the projection before each mutation, including
    /// mutations within the read recheck window.
    pub async fn prepare_mutation(&self, paths: &[PathBuf]) -> Result<(), IndexUnavailable> {
        let Some(project) = self.project() else {
            return Ok(());
        };
        let mut keys = Vec::new();
        for path in paths {
            if let Ok((key, _)) = self.index.resolve(project, path).await
                && !keys.contains(&key)
            {
                keys.push(key);
            }
        }
        self.prepare_keys(&keys, ReconcileTarget::WithProjection(None))
            .await
            .map(|_| ())
    }

    /// Explicit verification of the repository access of the Space at
    /// `space_path`: the shared service-ref probe of the remote, recorded in
    /// the evidence store the install shares with the desktop app.
    pub async fn verify_repository_access(
        &self,
        space_path: &Path,
    ) -> Result<RepositoryAccessSnapshot, GitError> {
        self.access
            .verify_requested(
                self.git().cli()?,
                space_path,
                &self.access_store()?,
                false,
                |_| {},
            )
            .await
    }

    /// Repository access of the Space at `space_path` from the evidence
    /// store the install shares with the desktop app. It never probes the
    /// remote; a repository without evidence is `unknown / not_checked`.
    pub async fn repository_access(
        &self,
        space_path: &Path,
    ) -> Result<RepositoryAccessSnapshot, GitError> {
        self.access
            .snapshot(self.git().cli()?, space_path, &self.access_store()?)
            .await
    }

    /// Authorizes a managed mutation of `repository` from the shared
    /// evidence store without a probe: only `local` and fresh `writable`
    /// evidence allow it.
    pub async fn require_mutation(&self, repository: &Path) -> Result<(), GitError> {
        self.access
            .require_mutation(self.git().cli()?, repository, &self.access_store()?)
            .await
            .map(|_| ())
    }

    /// Records proof that `repository` is writable in the shared evidence
    /// store, after a write of this process reached it.
    pub async fn record_writable_evidence(&self, repository: &Path) -> Result<(), GitError> {
        self.access
            .record_writable_evidence(self.git().cli()?, repository, &self.access_store()?)
            .await
            .map(|_| ())
    }

    /// Drops the access evidence the session caches for `repository`, so
    /// the next authorization reads the shared store again.
    pub async fn invalidate_repository_access(&self, repository: &Path) -> Result<(), GitError> {
        self.access
            .invalidate(self.git().cli()?, repository)
            .await
            .map(|_| ())
    }

    /// Reads the Spaces of the bound Project again after this process
    /// changed them, so the index resolves paths of a new Space to its own
    /// pool and no longer to the root. An unbound session has nothing to
    /// read.
    pub async fn reload_spaces(&self) -> Result<(), PageSourceError> {
        let Some(project) = self.project() else {
            return Ok(());
        };
        let cache = ProjectSpacesCache::from_project(project)?;
        self.index.replace_project_cache(project, cache).await;
        Ok(())
    }

    /// Closes every Routine store and index pool the session opened. The
    /// session stays bound; closing twice is harmless.
    pub async fn close(&self) {
        if let Some(project) = self.project() {
            if self.owns_routines {
                self.routines.close_project(project).await;
            }
            self.index.close_project(project).await;
        }
    }
    fn access_store(&self) -> Result<PathBuf, GitError> {
        self.access_store
            .clone()
            .or_else(super::device::repository_access_store)
            .ok_or_else(|| {
                GitError::General("the device-local Svode settings directory is unavailable".into())
            })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::git::access::{RepositoryAccessReason, RepositoryAccessStatus};
    use crate::index::freshness::IndexFreshnessStatus;

    fn project(root: &Path) {
        fs::create_dir_all(root.join(".svode")).unwrap();
        fs::write(
            root.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"child","repo":null}]}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("child/.svode")).unwrap();
        fs::write(root.join("child/.svode/config.json"), r#"{"name":"Child"}"#).unwrap();
    }

    fn files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn binding_reads_the_space_cache_and_opens_no_store() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let before = files(&root);

        let session = ProjectSession::new();
        assert_eq!(session.project(), None);
        let bound = session.open_project(&root).await.unwrap().to_path_buf();

        assert_eq!(bound, root);
        let child = IndexKey::Space {
            project: root.clone(),
            space_id: "child".to_string(),
        };
        assert_eq!(
            session.index().dir_for_key(&child).await.unwrap(),
            root.join("child")
        );
        assert!(session.index().existing_pool(&child).await.is_none());
        session.close().await;
        assert_eq!(files(&root), before);
    }

    #[tokio::test]
    async fn protected_short_shared_services_close_does_not_close_existing_routine_owner() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let routines = Arc::new(RoutineStoreState::new());
        // Existing separate fixture owner's pool, not opened by the short
        // session. Verify the same owner remains live after short close.
        let key = IndexKey::Root(root.clone());
        let pool = routines.get_or_create(&key, &root).await.unwrap();
        let services = SharedProjectSessionServices {
            git: Arc::new(GitRuntime::without_cli()),
            access: Arc::new(RepositoryAccessState::new()),
            nonces: Arc::new(WriteNonceRegistry::new()),
            actors: Arc::new(ActorCatalogState::new()),
            access_store: root.join("access.json"),
        };
        let session = ProjectSession::with_shared_services(routines.clone(), services.clone());
        assert!(session.shares_services(&routines, &services));
        assert!(std::ptr::eq(session.routine_stores(), routines.as_ref()));
        assert!(std::ptr::eq(session.git(), services.git.as_ref()));
        assert!(std::ptr::eq(session.nonces(), services.nonces.as_ref()));
        assert!(std::ptr::eq(session.actors(), services.actors.as_ref()));
        session.open_project(&root).await.unwrap(); // cache only
        session.close().await;
        assert!(!pool.is_closed());
        assert_eq!(routines.open_keys_for_project(&root).await, [key]);
        assert!(!session.index().is_project_open(&root).await);
        assert!(!root.join(".svode/index.db").exists());
        routines.close_all().await;
        assert!(pool.is_closed());
    }

    #[tokio::test]
    async fn a_bound_session_never_switches_project() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        project(&first);
        project(&second);

        let session = ProjectSession::new();
        session.open_project(&first).await.unwrap();
        session.open_project(&first.join("child/..")).await.unwrap();
        assert!(matches!(
            session.open_project(&second).await,
            Err(SessionError::OtherProject { .. })
        ));
        assert_eq!(
            session.project(),
            Some(first.canonicalize().unwrap().as_path())
        );
    }

    #[tokio::test]
    async fn reloading_spaces_resolves_a_new_space_to_its_own_pool() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let session = ProjectSession::new();
        session.reload_spaces().await.unwrap();
        session.open_project(&root).await.unwrap();
        let page = root.join("clients/plan.md");
        let (before, _) = session.index().resolve(&root, &page).await.unwrap();
        assert_eq!(before, IndexKey::Root(root.clone()));

        fs::create_dir_all(root.join("clients/.svode")).unwrap();
        fs::write(
            root.join("clients/.svode/config.json"),
            r#"{"name":"Clients"}"#,
        )
        .unwrap();
        fs::write(
            root.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"child","repo":null},{"id":"clients","path":"clients","repo":null}]}"#,
        )
        .unwrap();
        session.reload_spaces().await.unwrap();

        let (after, relative) = session.index().resolve(&root, &page).await.unwrap();
        assert_eq!(
            after,
            IndexKey::Space {
                project: root.clone(),
                space_id: "clients".to_string(),
            }
        );
        assert_eq!(relative, "plan.md");
    }

    #[tokio::test]
    async fn invalid_project_leaves_the_session_unbound() {
        let temp = tempfile::tempdir().unwrap();
        let session = ProjectSession::new();
        assert!(matches!(
            session.open_project(temp.path()).await,
            Err(SessionError::Project(PageSourceError::Missing(_)))
        ));
        assert_eq!(session.project(), None);
        project(temp.path());
        session.open_project(temp.path()).await.unwrap();
    }

    #[tokio::test]
    async fn close_releases_pools_opened_on_demand() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let session = ProjectSession::new();
        session.open_project(&root).await.unwrap();
        let key = IndexKey::Root(root.clone());
        let index = session.index().get_or_create(&key).await.unwrap();
        let routines = session
            .routine_stores()
            .get_or_create(&key, &root)
            .await
            .unwrap();
        session
            .routine_stores()
            .owner_paths(&key, &root)
            .await
            .unwrap();

        session.close().await;

        assert!(index.is_closed());
        assert!(routines.is_closed());
        assert_eq!(routines.size(), 0);
        assert!(session.index().existing_pool(&key).await.is_none());
        session.close().await;
    }

    async fn pages(session: &ProjectSession, key: &IndexKey) -> Vec<String> {
        let pool = session.index().existing_pool(key).await.unwrap();
        sqlx::query_scalar("SELECT file_path FROM pages ORDER BY file_path")
            .fetch_all(&pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_index_backed_read_builds_a_cold_index_and_joins_a_recent_check() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        fs::write(root.join("note.md"), "# Note\n").unwrap();
        fs::write(root.join("child/inner.md"), "# Inner\n").unwrap();
        let session = ProjectSession::new();
        session.open_project(&root).await.unwrap();
        let root_key = IndexKey::Root(root.clone());
        let child_key = IndexKey::Space {
            project: root.clone(),
            space_id: "child".to_string(),
        };

        let first = session
            .prepare_index(&[root_key.clone(), child_key.clone()])
            .await
            .unwrap();
        assert_eq!(first.status, IndexFreshnessStatus::Fresh);
        assert!(first.verified_at.is_some());
        assert_eq!(pages(&session, &root_key).await, ["note.md"]);
        assert_eq!(pages(&session, &child_key).await, ["inner.md"]);

        // Two reads inside the recheck window share one completed check:
        // an edit made meanwhile waits for the next check.
        fs::write(root.join("later.md"), "# Later\n").unwrap();
        let (again, concurrent) = tokio::join!(
            session.prepare_index(std::slice::from_ref(&root_key)),
            session.prepare_index(std::slice::from_ref(&root_key)),
        );
        assert_eq!(again.unwrap().verified_at, first.verified_at);
        assert_eq!(concurrent.unwrap().verified_at, first.verified_at);
        assert_eq!(pages(&session, &root_key).await, ["note.md"]);

        tokio::time::sleep(INDEX_RECHECK_WINDOW).await;
        let rechecked = session
            .prepare_index(std::slice::from_ref(&root_key))
            .await
            .unwrap();
        assert!(rechecked.verified_at > first.verified_at);
        assert_eq!(pages(&session, &root_key).await, ["later.md", "note.md"]);
        session.close().await;
    }

    #[tokio::test]
    async fn a_recent_read_cannot_certify_the_baseline_of_a_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        fs::write(root.join("schema.yaml"), "columns: []\nviews: []\n").unwrap();
        let path = root.join("note.md");
        fs::write(&path, "---\ntitle: Before\n---\n").unwrap();
        let session = ProjectSession::new();
        session.open_project(&root).await.unwrap();
        let key = IndexKey::Root(root.clone());
        session
            .prepare_index(std::slice::from_ref(&key))
            .await
            .unwrap();
        assert!(!root.join(".svode/routines.db").exists());
        assert!(
            session
                .index()
                .verified_within(&key, INDEX_RECHECK_WINDOW)
                .await
        );
        session
            .prepare_mutation(std::slice::from_ref(&path))
            .await
            .unwrap();
        let pool = session
            .index_updates()
            .routines_pool(session.index(), &key)
            .await
            .unwrap();
        let items: Vec<String> =
            sqlx::query_scalar("SELECT entry_path FROM routine_observation_baseline")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(items, ["note.md"]);

        // Even a checked projection can become stale before the next write.
        fs::write(&path, "---\ntitle: External\n---\n").unwrap();
        assert!(
            session
                .index()
                .verified_within(&key, INDEX_RECHECK_WINDOW)
                .await
        );
        session.prepare_mutation(&[path]).await.unwrap();
        let title: String = sqlx::query_scalar(
            "SELECT json_extract(snapshot_json, '$.title')
             FROM routine_observation_baseline WHERE entry_path = 'note.md'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(title, "External");
        session.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cached_projection_does_not_authorize_writing_after_store_loss() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let path = root.join("note.md");
        fs::write(&path, "# Note\n").unwrap();
        let key = IndexKey::Root(root.clone());
        let session = ProjectSession::standalone();
        session.open_project(&root).await.unwrap();
        session
            .prepare_mutation(std::slice::from_ref(&path))
            .await
            .unwrap();
        session.require_existing_standalone_routine_store();
        session
            .prepare_mutation(std::slice::from_ref(&path))
            .await
            .unwrap();
        let db = root.join(".svode/routines.db");
        fs::rename(&db, root.join("parked.db")).unwrap();
        assert!(
            session
                .index()
                .verified_within(&key, INDEX_RECHECK_WINDOW)
                .await
        );
        assert!(session.prepare_mutation(&[path]).await.is_err());
        session.prepare_index(&[key]).await.unwrap();
        assert!(!db.exists());
        session.close().await;
    }

    #[tokio::test]
    async fn a_mutation_prepares_only_the_pools_of_its_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        fs::write(root.join("note.md"), "# Note\n").unwrap();
        fs::write(root.join("child/inner.md"), "# Inner\n").unwrap();
        let session = ProjectSession::new();
        // An unbound session has no Project whose pools it could prepare.
        session
            .prepare_mutation(&[root.join("note.md")])
            .await
            .unwrap();
        assert!(!root.join(".svode/index.db").exists());

        session.open_project(&root).await.unwrap();
        session
            .prepare_mutation(&[root.join("note.md"), root.join(".svode/order.json")])
            .await
            .unwrap();
        let root_key = IndexKey::Root(root.clone());
        assert_eq!(pages(&session, &root_key).await, ["note.md"]);
        let child_key = IndexKey::Space {
            project: root.clone(),
            space_id: "child".to_string(),
        };
        assert!(session.index().existing_pool(&child_key).await.is_none());
        session.close().await;
    }

    #[tokio::test]
    async fn an_index_that_cannot_be_prepared_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let session = ProjectSession::new();
        session.open_project(&root).await.unwrap();
        // The index location is taken by a directory, so no pool opens.
        fs::create_dir_all(root.join(".svode/index.db")).unwrap();

        let error = session
            .prepare_index(&[IndexKey::Root(root.clone())])
            .await
            .unwrap_err();
        assert_eq!(error.diagnostics.len(), 1);
        assert_eq!(error.diagnostics[0].code, "index_unavailable");
        assert_eq!(error.diagnostics[0].space_id, None);
        session.close().await;
    }

    #[tokio::test]
    async fn repository_access_without_evidence_is_read_without_a_probe() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let session = ProjectSession::new();
        if session.git().cli().is_err() {
            return;
        }
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        let local = session.repository_access(&root).await.unwrap();
        assert_eq!(local.status, RepositoryAccessStatus::Local);
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/never.git",
        ]);
        let session = ProjectSession::new();
        let remote = session.repository_access(&root).await.unwrap();
        assert_eq!(remote.status, RepositoryAccessStatus::Unknown);
        assert_eq!(remote.reason, Some(RepositoryAccessReason::NotChecked));
    }
}
