//! Project service shared by the embedded and standalone runtimes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use svode_core::actors::resolver::ActorInvalidationPayload;
use svode_core::git::state::detected_cli;
use svode_core::index::IndexKey;
use svode_core::index::knowledge::{KnowledgeFilters, KnowledgeResponse, KnowledgeScope};
use svode_core::index::project::SpacesChange;
use svode_core::index::resolver::SpaceStatus;
use svode_core::index::state::IndexRuntimeState;
use svode_core::index::update::{IndexUpdateError, IndexUpdateState};
use svode_core::page::PageSourceError;
use svode_core::routines::RoutineStoreError;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::routines::store_state::StartupRoutineStoreHold;
use svode_core::routines::store_state::{RoutineStoreScopeGuard, RoutineStoreState};
use svode_core::runtime::session::SessionError;
use svode_core::system_path;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use crate::apps::process::{
    AppProcessAdmission, AppProcessNotification, AppProcessState, AppProjectHold,
};
use crate::git::service::GitService;
use crate::project_sessions::{ProjectSessions, RequestSession};
use crate::signals::{ActorSignal, ProjectSignal, Signal};
use crate::watcher::FileWatcher;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod startup;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use startup::{
    AcceptedCurrentRoutineExecution, CurrentAutomaticDispatchError, CurrentAutomaticRoutineRequest,
    CurrentLocalAutomaticRefusal, CurrentManualAdmissionRefusal, CurrentManualDispatchError,
    CurrentRoutineAction, CurrentRoutineDispatch, CurrentRoutineDispatchRequest,
    CurrentRoutineFence, CurrentRoutinePreflightError, CurrentRoutinePromptRefusal,
    CurrentRoutinePromptResult, CurrentRoutineReady, CurrentRoutineTaskOutcome,
    CurrentSchedulerDispatches, LocalMcpActiveContextUpdate, ManagedAgentOrigin,
    PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT, PreparedCurrentAutomaticAcpDispatch,
    PreparedCurrentAutomaticDispatch, PreparedCurrentAutomaticIntent,
    PreparedCurrentAutomaticPropertyDispatch, PreparedCurrentManualDispatch,
    PreparedCurrentManualExecution, PreparedCurrentRoutineExecution, PreparedLocalMcpClaim,
    ProtectedConfigRepair, ProtectedTopology, RoutineCatalogReadSource, StartupRecoveryMarker,
    StartupRecoveryProject, StartupRecoveryReport, StartupRecoveryState,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use startup::{CurrentPropertySelection, CurrentRoutineExecutionCustody, StartupGate};

const REINDEX_PARALLELISM: usize = 4;

/// Effects supplied by the host until watcher, Git and storage delivery move
/// to the common runtime. Each notification describes a decision already made
/// by the project service.
pub trait ProjectHost {
    fn git(&self) -> Option<&GitService> {
        None
    }

    fn repair_project(&self, project: &Path) -> impl Future<Output = ()> + Send;
    fn repair_scope(&self, project: &Path, dir: &Path) -> impl Future<Output = ()> + Send;
    fn release_index_keys(&self, keys: Vec<IndexKey>) -> impl Future<Output = ()> + Send;
    fn space_unready(&self, key: IndexKey) -> impl Future<Output = ()> + Send;
    fn publish(&self, signal: ProjectSignal);
    fn commit_creations(&self, project: &Path);
    fn retire_web_sources(&self, _project: &Path) {}
    fn admit_index_work(
        &self,
        _project: &Path,
    ) -> Result<Option<crate::lifecycle::WorkLease>, crate::RuntimeError> {
        Ok(None)
    }
}

pub struct ProjectRuntime {
    index: IndexRuntimeState,
    storage: crate::storage::lfs::StorageRuntime,
    apps: AppProcessState,
    routines: Arc<RoutineStoreState>,
    updates: IndexUpdateState<'static>,
    sessions: ProjectSessions,
    watchers: FileWatcher,
    // A project stays served if its configuration or cache cannot be opened.
    served_roots: Mutex<HashSet<PathBuf>>,
    claims: Arc<Claims>,
    lifecycle: Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
    index_tasks: Mutex<HashMap<IndexKey, JoinHandle<()>>>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    startup: Option<Arc<StartupGate>>,
}

type Claims = Mutex<HashMap<PathBuf, ProjectClaim>>;

#[derive(Clone)]
struct ProjectClaim {
    lease: crate::local::ProjectLease,
    // Bind only a recovery-only acquisition to its exact current registry
    // identity. Keep this witness beside the sole physical claim, never in
    // a second owner or logical-project registry.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    startup_registration: Option<startup::Registration>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    ephemeral: Option<startup::EphemeralClaimEntry>,
}

impl ProjectClaim {
    fn ordinary(lease: crate::local::ProjectLease) -> Self {
        Self {
            lease,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            startup_registration: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            ephemeral: None,
        }
    }
}

/// The existing terminal hold, retaining the same physical ProjectLease.
/// The runtime's claim map is observed weakly; a terminal cannot keep a
/// replaced ProjectRuntime authoritative just by retaining its old lock.
#[derive(Clone)]
pub struct RetainedTerminalProject {
    lease: Arc<crate::local::ProjectLease>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    root: PathBuf,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    runtime_claims: Weak<Claims>,
}

impl RetainedTerminalProject {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn lease(&self) -> &crate::local::ProjectLease {
        &self.lease
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn belongs_to(&self, runtime: &ProjectRuntime, project: &Path) -> bool {
        self.root == project
            && self.runtime_claims.ptr_eq(&Arc::downgrade(&runtime.claims))
            && runtime.owns_project_lease(project, &self.lease)
    }

    /// Pass the very same hold into the existing finished/Git seam.
    pub(crate) fn into_turn_hold(self) -> svode_agents::turns::TurnHold {
        self.lease
    }
}

enum IndexJob {
    Reconcile(Arc<Semaphore>),
    Rebuild,
}

impl Default for ProjectRuntime {
    fn default() -> Self {
        Self::with_routine_policy(
            false,
            Arc::default(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
        )
    }
}

/// A read/index-first operational store must still belong to the admitted
/// project and its current ready Space. Observe the existing owners, never
/// acquire a separate OS claim or keep a project alive through the store Arc.
struct ClaimedRoutineStoreScope {
    claims: Weak<Claims>,
    index: IndexRuntimeState,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    startup: Weak<StartupGate>,
}

impl RoutineStoreScopeGuard for ClaimedRoutineStoreScope {
    fn hold<'a>(
        &'a self,
        key: &'a IndexKey,
        space_dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>>
    {
        Box::pin(async move {
            let denied = || {
                RoutineStoreError::General(
                    "Routines source is not a claimed, ready standalone Project or Space".into(),
                )
            };
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if self
                .startup
                .upgrade()
                .is_some_and(|gate| gate.topology_blocks_store(key.project()))
            {
                return Err(denied());
            }
            let claims = self.claims.upgrade().ok_or_else(denied)?;
            let claim = claims
                .lock()
                .unwrap()
                .get(key.project())
                .map(|entry| entry.lease.clone())
                .ok_or_else(denied)?;
            if !claim.is_standalone() || claim.validate(key.project()).is_err() {
                return Err(denied());
            }

            let expected = {
                let cache = self.index.spaces_cache.lock().await;
                let project = cache.get(key.project()).ok_or_else(denied)?;
                match key {
                    IndexKey::Root(root) => root.clone(),
                    IndexKey::Space {
                        project: root,
                        space_id,
                    } => {
                        if project.status_by_id.get(space_id) != Some(&SpaceStatus::Ready) {
                            return Err(denied());
                        }
                        root.join(project.folder_by_id.get(space_id).ok_or_else(denied)?)
                    }
                }
            };
            let root = key.project().canonicalize()?;
            let source = expected.canonicalize()?;
            if expected != space_dir
                || source != space_dir.canonicalize()?
                || (matches!(key, IndexKey::Space { .. })
                    && (source == root || !source.starts_with(&root)))
                || !source.is_dir()
                || claim.validate(key.project()).is_err()
                || !claims
                    .lock()
                    .unwrap()
                    .get(key.project())
                    .is_some_and(|current| {
                        current
                            .lease
                            .matches_generation(&claim.observe_generation())
                    })
            {
                return Err(denied());
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if self
                .startup
                .upgrade()
                .is_some_and(|gate| gate.topology_blocks_store(key.project()))
            {
                return Err(denied());
            }
            Ok(Box::new(claim) as Box<dyn Send + Sync>)
        })
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn hold_dormant(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        self.startup
            .upgrade()
            .ok_or_else(|| RoutineStoreError::General("Registered source is unavailable".into()))?
            .hold_registered_store(key, space_dir, true)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn hold_startup(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        self.startup
            .upgrade()
            .ok_or_else(|| {
                RoutineStoreError::General("Startup source scope is unavailable".into())
            })?
            .hold_store(key, space_dir)
    }
}

impl ProjectRuntime {
    /// Prepared standalone composition only. The ordinary embedded and
    /// remote defaults and Stage 9 request sessions remain unchanged.
    pub fn prepared_routines() -> Self {
        Self::with_routine_policy(
            true,
            Arc::default(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
        )
    }

    fn with_routine_policy(
        protected: bool,
        claims: Arc<Claims>,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))] startup: Option<
            Arc<StartupGate>,
        >,
    ) -> Self {
        let index = IndexRuntimeState::default();
        let routines = Arc::new(if protected {
            let scope = Arc::new(ClaimedRoutineStoreScope {
                claims: Arc::downgrade(&claims),
                index: index.clone(),
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                startup: startup.as_ref().map(Arc::downgrade).unwrap_or_default(),
            });
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if startup.is_some() {
                RoutineStoreState::protected_startup_recovery(scope)
            } else {
                RoutineStoreState::protected_initial_open(scope)
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            RoutineStoreState::protected_initial_open(scope)
        } else {
            RoutineStoreState::new()
        });
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let sessions = if startup.is_some() {
            ProjectSessions::protected()
        } else {
            ProjectSessions::new()
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let sessions = ProjectSessions::new();
        Self {
            index,
            storage: Default::default(),
            apps: AppProcessState::default(),
            updates: IndexUpdateState::new(routines.clone()),
            routines,
            sessions,
            watchers: FileWatcher::default(),
            served_roots: Mutex::default(),
            claims,
            lifecycle: Mutex::default(),
            index_tasks: Mutex::default(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            startup,
        }
    }
}

/// A provisioning operation retains the same physical claim as project service
/// without publishing operational stores. The ProjectAccess owner serializes
/// preparation against explicit opening/retirement.
pub struct PreparationClaim<'a> {
    runtime: &'a ProjectRuntime,
    inserted: Option<PathBuf>,
}

impl Drop for PreparationClaim<'_> {
    fn drop(&mut self) {
        if let Some(project) = self.inserted.take() {
            self.runtime.claims.lock().unwrap().remove(&project);
        }
    }
}

impl ProjectRuntime {
    pub fn startup_allows_path(&self, _path: &Path) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(gate) = &self.startup {
            return gate.allows_path(_path);
        }
        true
    }

    pub fn index(&self) -> &IndexRuntimeState {
        &self.index
    }

    pub fn apps(&self) -> &AppProcessState {
        &self.apps
    }

    // The registry and index can use a display path, while an App owner is
    // always canonical. Use the existing project's lifecycle gate and claim.
    fn app_project_key(&self, project: &Path) -> PathBuf {
        let canonical = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
        self.served_roots
            .lock()
            .unwrap()
            .iter()
            .find(|root| std::fs::canonicalize(root).is_ok_and(|path| path == canonical))
            .cloned()
            .unwrap_or_else(|| project.to_path_buf())
    }

    /// An accepted embedded mutation must finish or roll back before closing
    /// its project's index/claim. The same lifecycle gate is already used by
    /// project open/close; standalone admissions have their WorkLease.
    pub async fn guard_open_project_mutation(
        &self,
        project: &Path,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let project = self.app_project_key(project);
        let guard = self.lifecycle_gate(&project).lock_owned().await;
        (self.startup_allows_path(&project) && self.index.is_project_open(&project).await)
            .then_some(guard)
    }

    pub async fn app_project_open(&self, project: &Path) -> bool {
        self.index
            .is_project_open(&self.app_project_key(project))
            .await
    }

    pub async fn admit_app_process(
        &self,
        project: &Path,
        space_id: Option<&str>,
        owner: &Path,
        open_owner: impl FnOnce() -> bool + Send,
        work: Option<Arc<crate::lifecycle::WorkLease>>,
        notify: AppProcessNotification,
    ) -> Result<AppProcessAdmission, crate::error::AppError> {
        let project = self.app_project_key(project);
        let gate = self.lifecycle_gate(&project);
        let _lifecycle = gate.lock().await;
        if !self.startup_allows_path(&project) {
            return Err(crate::apps::process::app_project_not_open());
        }
        let open_hold = if self.index.is_project_open(&project).await && open_owner() {
            let hold = AppProjectHold {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                claim: self
                    .claims
                    .lock()
                    .unwrap()
                    .get(&project)
                    .map(|entry| entry.lease.clone())
                    .ok_or_else(crate::apps::process::app_project_not_open)?,
                // The legacy Windows embedded Desktop has no claim. The
                // standalone server supplies one and open_owner verifies it.
                #[cfg(windows)]
                claim: self
                    .claims
                    .lock()
                    .unwrap()
                    .get(&project)
                    .map(|entry| entry.lease.clone()),
                _work: work,
            };
            Some(hold)
        } else {
            None
        };
        self.apps
            .admit(&project, space_id, owner, open_hold, notify)
    }

    pub fn storage(&self) -> &crate::storage::lfs::StorageRuntime {
        &self.storage
    }

    pub fn routines(&self) -> &Arc<RoutineStoreState> {
        &self.routines
    }

    pub fn index_updates(&self) -> &IndexUpdateState<'static> {
        &self.updates
    }

    pub(crate) fn watchers(&self) -> &FileWatcher {
        &self.watchers
    }

    pub fn sessions(&self) -> &ProjectSessions {
        &self.sessions
    }

    #[cfg(test)]
    pub(crate) fn with_idle(idle: std::time::Duration) -> Self {
        Self {
            sessions: ProjectSessions::with_idle(idle),
            ..Self::default()
        }
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn protected_session_idle_for_test(&mut self, idle: std::time::Duration) {
        assert!(self.sessions.is_protected());
        self.sessions = ProjectSessions::with_policy(idle, true);
    }

    #[cfg(test)]
    pub(crate) async fn await_index_tasks(&self) -> Vec<IndexKey> {
        let tasks = std::mem::take(&mut *self.index_tasks.lock().unwrap());
        let mut rebuilt = Vec::new();
        for (key, task) in tasks {
            task.await.unwrap();
            rebuilt.push(key);
        }
        rebuilt
    }

    fn lifecycle_gate(&self, project: &Path) -> Arc<AsyncMutex<()>> {
        let mut gates = self.lifecycle.lock().unwrap();
        if let Some(gate) = gates.get(project).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(AsyncMutex::default());
        gates.insert(project.to_path_buf(), Arc::downgrade(&gate));
        gate
    }

    /// Serialize watcher effects with service closure and Spaces reconciliation.
    /// Recheck the scope after acquiring the gate because a Space may remain
    /// served under another project when this one closes.
    pub(crate) async fn observation_gate(
        &self,
        space: &Path,
    ) -> (Option<PathBuf>, OwnedMutexGuard<()>) {
        loop {
            let project = self.project_for_path(space);
            let gate = self.lifecycle_gate(project.as_deref().unwrap_or(space));
            let guard = gate.lock_owned().await;
            if self.project_for_path(space) == project {
                return (project, guard);
            }
        }
    }

    pub(crate) async fn serves_observed_space(&self, project: &Path, space: &Path) -> bool {
        let space = PathBuf::from(system_path::user_facing_path(space));
        self.observed_dirs(self.index.keys_for_project(project).await)
            .await
            .contains(&space)
    }

    async fn observed_dirs(&self, keys: Vec<IndexKey>) -> HashSet<PathBuf> {
        let mut dirs = HashSet::new();
        for key in keys {
            if let Ok(path) = self.index.dir_for_key(&key).await {
                dirs.insert(PathBuf::from(system_path::user_facing_path(&path)));
            }
        }
        dirs
    }

    async fn retire_observations(&self, project: &Path, mut departed: HashSet<PathBuf>) {
        if departed.is_empty() {
            return;
        }
        let others = self.served_roots.lock().unwrap().clone();
        for other in others.into_iter().filter(|other| other != project) {
            let root = system_path::user_facing_path(&other);
            if !departed.iter().any(|path| path.starts_with(&root)) {
                continue;
            }
            let ready = self
                .observed_dirs(self.index.keys_for_project(&other).await)
                .await;
            departed.retain(|path| !ready.contains(path));
        }
        if !departed.is_empty() {
            self.watchers.retire(&departed);
        }
    }

    #[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
    pub async fn open_project(
        &self,
        host: &impl ProjectHost,
        project: &Path,
    ) -> Result<(), PageSourceError> {
        if self.routines.is_protected() {
            return Err(PageSourceError::Access(project.display().to_string()));
        }
        let gate = self.lifecycle_gate(project);
        let _lifecycle = gate.lock().await;
        self.open_project_locked(host, project).await
    }

    /// Register an already acquired physical lease for the Git host's
    /// authorization checks during preparation. Do not open stores or replace
    /// a previously served project's claim.
    pub fn preparation_claim(
        &self,
        project: &Path,
        claim: crate::local::ProjectLease,
    ) -> Result<PreparationClaim<'_>, crate::error::AppError> {
        let path = project.canonicalize()?;
        if !self.startup_allows_path(&path) {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if !self
                .startup
                .as_ref()
                .is_some_and(|gate| gate.allows_preparation(&path, &claim))
            {
                return Err(crate::local::LocalError::UnknownOwner(path).into());
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            return Err(crate::local::LocalError::UnknownOwner(path).into());
        }
        claim.validate(&path)?;
        let mut claims = self.claims.lock().unwrap();
        let inserted = if let Some(existing) = claims.get(&path) {
            existing.lease.validate(&path)?;
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if existing.startup_registration.is_some()
                && !existing
                    .lease
                    .matches_generation(&claim.observe_generation())
            {
                return Err(crate::local::LocalError::UnknownOwner(path).into());
            }
            None
        } else {
            claims.insert(path.clone(), ProjectClaim::ordinary(claim));
            Some(path)
        };
        Ok(PreparationClaim {
            runtime: self,
            inserted,
        })
    }

    /// Retain ownership over preparation, watchers, stores and their cleanup.
    pub async fn open_claimed_project(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        claim: crate::local::ProjectLease,
    ) -> Result<(), crate::error::AppError> {
        let gate = self.lifecycle_gate(project);
        let _lifecycle = gate.lock().await;
        let verified_path = project.to_path_buf();
        let claim = tokio::task::spawn_blocking(move || {
            claim.validate(&verified_path)?;
            Ok::<_, crate::local::LocalError>(claim)
        })
        .await
        .map_err(crate::local::LocalError::from)??;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .startup
            .as_ref()
            .is_some_and(|gate| !gate.allows_project_open(project, &claim))
        {
            return Err(crate::local::LocalError::UnknownOwner(project.to_path_buf()).into());
        }
        // A protected ordinary open is a real writer handover. The
        // existing short/served request owner must drain before any pool
        // is opened or replaced; a bounded wait is not permission.
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(gate) = &self.startup
            && (!self.sessions.close_at(project).await
                || !gate.allows_project_open(project, &claim))
        {
            return Err(crate::local::LocalError::UnknownOwner(project.to_path_buf()).into());
        }
        {
            let mut claims = self.claims.lock().unwrap();
            if self.routines.is_protected() {
                let witness = claim.observe_generation();
                if !claim.is_standalone()
                    || claims.iter().any(|(path, existing)| {
                        if path == project {
                            !existing.lease.matches_generation(&witness)
                        } else {
                            existing.lease.matches_generation(&witness)
                        }
                    })
                {
                    return Err(
                        crate::local::LocalError::UnknownOwner(project.to_path_buf()).into(),
                    );
                }
            }
            // The ordinary open of a retained recovery claim consumes the
            // same generation, preserving its exact registered-source witness.
            if self.routines.is_protected() {
                claims
                    .entry(project.to_path_buf())
                    .or_insert_with(|| ProjectClaim::ordinary(claim));
            } else {
                claims.insert(project.to_path_buf(), ProjectClaim::ordinary(claim));
            }
        }
        Ok(self.open_project_locked(host, project).await?)
    }

    async fn open_project_locked(
        &self,
        host: &impl ProjectHost,
        project: &Path,
    ) -> Result<(), PageSourceError> {
        self.stop_project_index_tasks(project).await;
        if self.startup_allows_path(project) {
            host.repair_project(project).await;
        }
        if !self.startup_allows_path(project) {
            return Err(PageSourceError::Access(project.display().to_string()));
        }
        let prepared = self
            .index
            .open_project_with_routines(project, &self.routines)
            .await;
        self.served_roots
            .lock()
            .unwrap()
            .insert(project.to_path_buf());
        // Existing short-lived requests keep their original lease; new
        // requests see the prepared project after the cache is published.
        self.sessions.close(project).await;
        let (keys, closed) = prepared?;
        self.apps.activate_project(project);
        host.release_index_keys(closed.into_iter().collect()).await;
        for key in &keys {
            let result = match self.index.dir_for_key(key).await {
                Ok(dir) => self.routines.get_or_create(key, &dir).await.map(|_| ()),
                Err(error) => {
                    tracing::warn!(?key, "cannot resolve routines pool directory: {error}");
                    continue;
                }
            };
            if let Err(error) = result {
                tracing::warn!(?key, "open routines pool failed: {error}");
            }
        }
        let semaphore = Arc::new(Semaphore::new(REINDEX_PARALLELISM));
        for key in keys {
            self.spawn_index_task(host, key, IndexJob::Reconcile(semaphore.clone()));
        }
        if self.startup_allows_path(project) {
            host.commit_creations(project);
        }
        Ok(())
    }

    /// During the Desktop transition a separately held Routine scheduler
    /// keeps the operational stores alive after the window releases a project.
    pub async fn close_project(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        keep_routine_stores: bool,
    ) {
        self.close_project_resources(host, project, keep_routine_stores, true, || true)
            .await;
    }

    /// Release the window's project resources without ending retained Apps.
    pub async fn close_project_if(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        keep_routine_stores: bool,
        should_close: impl FnOnce() -> bool + Send,
    ) {
        self.close_project_resources(host, project, keep_routine_stores, false, should_close)
            .await;
    }

    async fn close_project_resources(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        keep_routine_stores: bool,
        stop_apps: bool,
        should_close: impl FnOnce() -> bool + Send,
    ) {
        let gate = self.lifecycle_gate(project);
        let _lifecycle = gate.lock().await;
        if !should_close() || !self.startup_allows_path(project) {
            return;
        }
        if self.sessions.is_protected()
            && (!self.sessions.close_at(project).await || !self.startup_allows_path(project))
        {
            return;
        }
        host.retire_web_sources(project);
        if stop_apps {
            self.apps.stop_project(project);
        }
        let dirs = self
            .observed_dirs(self.index.keys_for_project(project).await)
            .await;
        self.retire_observations(project, dirs.clone()).await;
        self.served_roots.lock().unwrap().remove(project);
        self.retire_git(host, dirs).await;
        self.stop_project_index_tasks(project).await;
        let closed = self.index.close_project(project).await;
        host.release_index_keys(closed.into_iter().collect()).await;
        self.sessions.close(project).await;
        if !keep_routine_stores || self.routines.is_protected() {
            self.close_routine_stores(project).await;
        }
        if self.startup_allows_path(project) {
            let mut claims = self.claims.lock().unwrap();
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if claims
                .get(project)
                .is_some_and(|claim| claim.startup_registration.is_some())
            {
                // The clean cut is a retained recovery claim, not a served
                // window. Losing the last reader must not invalidate it.
                return;
            }
            claims.remove(project);
        }
    }

    pub async fn close_routine_stores(&self, project: &Path) {
        if !self.startup_allows_path(project) {
            return;
        }
        self.routines.close_project(project).await;
        if let Ok(canonical) = std::fs::canonicalize(project)
            && canonical != project
        {
            self.routines.close_project(&canonical).await;
        }
    }

    async fn retire_git(&self, host: &impl ProjectHost, departed: HashSet<PathBuf>) {
        let Some(git) = host.git().filter(|_| !departed.is_empty()) else {
            return;
        };
        let projects = self.served_roots.lock().unwrap().clone();
        let mut remaining = HashSet::new();
        for project in projects {
            remaining.extend(
                self.observed_dirs(self.index.keys_for_project(&project).await)
                    .await,
            );
        }
        git.retire_project_paths(departed, remaining);
    }

    /// Called once the host has stopped accepting work and its scheduler has
    /// released its stores. Include caches opened without a served project.
    pub async fn close_all(&self, host: &impl ProjectHost) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .startup
            .as_ref()
            .is_some_and(|gate| !gate.allows_shutdown())
        {
            return;
        }
        if self.sessions.is_protected() && !self.sessions.drain_all().await {
            return;
        }
        self.apps.kill_all();
        self.watchers.clear();
        let mut projects = self.served_roots.lock().unwrap().clone();
        projects.extend(self.claims.lock().unwrap().keys().cloned());
        projects.extend(self.index.project_roots().await);
        for project in projects {
            self.close_project(host, &project, false).await;
        }
        if self.sessions.drain_all().await {
            self.routines.close_all().await;
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            {
                let served_closed = self.served_roots.lock().unwrap().is_empty();
                if served_closed
                    && self.index.project_roots().await.is_empty()
                    && self
                        .startup
                        .as_ref()
                        .is_some_and(|gate| gate.allows_shutdown())
                {
                    // Keep the startup claims through every individual close;
                    // releasing any earlier would invalidate the complete cut.
                    // Full host shutdown releases them together after draining.
                    self.claims
                        .lock()
                        .unwrap()
                        .retain(|_, claim| claim.startup_registration.is_none());
                }
            }
        }
    }

    /// Retain precisely the project chosen for a terminal, not overlapping Projects.
    pub fn hold_project(&self, project: &Path) -> Option<RetainedTerminalProject> {
        if !self.startup_allows_path(project) {
            return None;
        }
        let claims = self.claims.lock().unwrap();
        let claim = &claims.get(project)?.lease;
        claim.validate(project).ok()?;
        Some(RetainedTerminalProject {
            lease: Arc::new(claim.clone()),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            root: project.to_path_buf(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            runtime_claims: Arc::downgrade(&self.claims),
        })
    }

    /// Keep background work on a managed repository inside the lifetime of
    /// every served project that contains it or is contained by it.
    pub fn hold_repository(&self, repository: &Path) -> Option<svode_agents::turns::TurnHold> {
        // Git's work owner canonicalizes the repository, while registry
        // paths may use symlink aliases. Match the physical tree as well
        // as the original lexical path, without resolving under the mutex.
        let claims = self.claims.lock().unwrap().clone();
        if claims.is_empty() {
            return None;
        }
        let canonical_repository = repository.canonicalize().ok();
        let overlaps =
            |left: &Path, right: &Path| left.starts_with(right) || right.starts_with(left);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self.startup.is_some()
            && claims.keys().any(|root| {
                let matched = overlaps(root, repository)
                    || canonical_repository.as_ref().is_some_and(|repository| {
                        root.canonicalize()
                            .is_ok_and(|root| overlaps(&root, repository))
                    });
                matched && !self.startup_allows_path(root)
            })
        {
            return None;
        }
        let holds: Vec<_> = claims
            .into_iter()
            .filter_map(|(root, claim)| {
                let matched = overlaps(&root, repository)
                    || canonical_repository.as_ref().is_some_and(|repository| {
                        root.canonicalize()
                            .is_ok_and(|root| overlaps(&root, repository))
                    });
                matched.then_some(claim.lease)
            })
            .collect();
        (!holds.is_empty()).then(|| Arc::new(holds) as svode_agents::turns::TurnHold)
    }

    /// Revalidate the owned folder before admitting work by its registry path.
    pub fn owns_project(&self, project: &Path) -> bool {
        self.claims
            .lock()
            .unwrap()
            .get(project)
            .is_some_and(|claim| claim.lease.validate(project).is_ok())
    }

    /// Reobserve the actual lease retained by this runtime composition, not
    /// just an equivalent project folder or another owner's lock generation.
    pub(crate) fn owns_project_lease(
        &self,
        project: &Path,
        expected: &crate::local::ProjectLease,
    ) -> bool {
        self.claims
            .lock()
            .unwrap()
            .get(project)
            .is_some_and(|claim| {
                claim
                    .lease
                    .matches_generation(&expected.observe_generation())
                    && claim.lease.validate(project).is_ok()
            })
    }

    /// Repository source permission follows the actual retained project
    /// claim, including preparation before the index is published. A nested
    /// independently claimed repository does not authorize its physical parent.
    pub fn claimed_project_for_path(&self, path: &Path) -> Option<PathBuf> {
        let path = path.canonicalize().ok()?;
        let root = self
            .claims
            .lock()
            .unwrap()
            .iter()
            .filter(|(root, claim)| path.starts_with(root) && claim.lease.validate(root).is_ok())
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, _)| root.clone())?;
        if self.startup_allows_path(&root) {
            return Some(root);
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(gate) = &self.startup {
            let claim = self.claims.lock().unwrap().get(&root)?.lease.clone();
            if gate.allows_preparation(&root, &claim) {
                return Some(root);
            }
        }
        None
    }

    pub fn project_for_path(&self, path: &Path) -> Option<PathBuf> {
        let path = system_path::user_facing_path(path);
        let path = Path::new(&path);
        self.served_roots
            .lock()
            .unwrap()
            .iter()
            .filter(|root| path.starts_with(Path::new(&system_path::user_facing_path(root))))
            .max_by_key(|root| root.components().count())
            .cloned()
    }

    /// Resolve delivery by the physical repository, never by its opaque
    /// catalogue identity (which remains in the published evidence).
    pub fn actor_invalidation_signals(
        &self,
        repository: &Path,
        evidence: ActorInvalidationPayload,
    ) -> impl Iterator<Item = Signal> {
        let repository =
            std::fs::canonicalize(repository).unwrap_or_else(|_| repository.to_owned());
        self.projects_sharing_repository(&repository)
            .into_iter()
            .map(move |project_path| {
                Signal::Actors(ActorSignal::CatalogInvalidated {
                    project_path,
                    evidence: evidence.clone(),
                })
            })
    }

    pub fn agent_actor_invalidation_signals(
        &self,
        project: &Path,
        owner: &Path,
    ) -> impl Iterator<Item = Signal> {
        let owner = std::fs::canonicalize(owner).unwrap_or_else(|_| owner.to_path_buf());
        let project_path = system_path::user_facing_path(project);
        let mut projects = self.projects_sharing_repository(&owner);
        // A Space can be open independently and as a registered child.
        projects.retain(|candidate| {
            candidate == &project_path
                || crate::actors::validate_registered_owner(Path::new(candidate), &owner).is_ok()
        });
        projects.insert(project_path);
        let owner_path = system_path::user_facing_path(&owner);
        projects.into_iter().map(move |project_path| {
            Signal::Actors(ActorSignal::AgentActorsInvalidated {
                project_path,
                owner_path: owner_path.clone(),
            })
        })
    }

    pub fn projects_sharing_repository(&self, repository: &Path) -> HashSet<String> {
        let repository = system_path::user_facing_path(repository);
        let repo_path = Path::new(&repository);
        let mut projects = self
            .served_roots
            .lock()
            .unwrap()
            .iter()
            .map(|root| system_path::user_facing_path(root))
            .filter(|root| {
                let root = Path::new(root);
                repo_path.starts_with(root) || root.starts_with(repo_path)
            })
            .collect::<HashSet<_>>();
        projects.insert(repository);
        projects
    }

    pub async fn reconcile_spaces(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        external: bool,
    ) -> Result<SpacesChange, PageSourceError> {
        let gate = self.lifecycle_gate(project);
        let _lifecycle = gate.lock().await;
        self.reconcile_spaces_locked(host, project, external).await
    }

    pub async fn refresh_after_root_pull(
        &self,
        host: &impl ProjectHost,
        project: &Path,
    ) -> Result<(), PageSourceError> {
        let gate = self.lifecycle_gate(project);
        let _lifecycle = gate.lock().await;
        self.stop_project_index_tasks(project).await;
        if self.startup_allows_path(project) {
            host.repair_project(project).await;
        }
        self.reconcile_spaces_locked(host, project, true).await?;
        Ok(())
    }

    // Callers already hold this project's lifecycle gate.
    pub(crate) async fn reconcile_spaces_locked(
        &self,
        host: &impl ProjectHost,
        project: &Path,
        external: bool,
    ) -> Result<SpacesChange, PageSourceError> {
        if !self.startup_allows_path(project) {
            // An external or partial topology is not a writer handover.
            // Keep the original index and operational store owners intact.
            return Err(PageSourceError::Access(project.display().to_string()));
        }
        let mut change = self.index.spaces_change(project).await?;
        if change.is_empty() {
            return Ok(change);
        }
        if self.sessions.is_protected() {
            if !self.sessions.close_at(project).await {
                return Err(PageSourceError::Access(project.display().to_string()));
            }
            change = self.index.spaces_change(project).await?;
            if change.is_empty() {
                return Ok(change);
            }
        }
        let ready = change_ready_dirs(project, &change);
        if self.startup_allows_path(project) {
            for dir in &ready {
                host.repair_scope(project, dir).await;
            }
        }
        let departed = change_departed_keys(project, &change);
        let mut dirs = self.observed_dirs(departed.clone()).await;
        for dir in ready {
            dirs.remove(Path::new(&system_path::user_facing_path(&dir)));
        }
        self.retire_observations(project, dirs.clone()).await;
        for key in &departed {
            self.stop_index_task(key).await;
        }
        let rebuild = self
            .index
            .apply_spaces_change_with_routines(project, &change, &self.routines)
            .await;
        self.retire_git(host, dirs).await;
        host.release_index_keys(departed).await;
        if let Err(error) = self.routines.reconcile_project(&self.index, project).await {
            tracing::warn!("routine pools did not follow the spaces of the project: {error}");
        }
        for space in &change.changed {
            if matches!(space.new, SpaceStatus::Missing | SpaceStatus::Broken) {
                host.space_unready(IndexKey::Space {
                    project: project.to_path_buf(),
                    space_id: space.id.clone(),
                })
                .await;
            }
        }
        for key in rebuild {
            self.spawn_index_task(host, key, IndexJob::Rebuild);
        }
        for signal in space_events(project, &change) {
            host.publish(signal);
        }
        if external && !change.added.is_empty() && self.startup_allows_path(project) {
            host.commit_creations(project);
        }
        Ok(change)
    }

    /// Knowledge snapshot, search and neighbors. An unserved project is read
    /// from its short-lived session, as for an MCP read.
    pub async fn read_project_knowledge(
        &self,
        project: &Path,
        scope: Option<KnowledgeScope>,
        query: Option<&str>,
        node_offset: Option<usize>,
        edge_offset: Option<usize>,
        node_limit: Option<usize>,
        edge_limit: Option<usize>,
        search_limit: Option<usize>,
        filters: KnowledgeFilters,
    ) -> Result<KnowledgeResponse, SessionError> {
        let request = RequestSession::default();
        let project = request
            .prepare_search(
                &self.sessions,
                &self.index,
                project,
                scope.as_ref().unwrap_or(&KnowledgeScope::Project),
            )
            .await?;
        Ok(svode_core::index::service::read_project_knowledge(
            request.selected_index(&self.index),
            &project,
            scope,
            query,
            node_offset,
            edge_offset,
            node_limit,
            edge_limit,
            search_limit,
            filters,
        )
        .await)
    }

    /// Knowledge snapshot, search and neighbors for a served or protected
    /// registered unserved project.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_project_knowledge_with_services(
        &self,
        project: &Path,
        services: Option<svode_core::runtime::session::SharedProjectSessionServices>,
        scope: Option<KnowledgeScope>,
        query: Option<&str>,
        node_offset: Option<usize>,
        edge_offset: Option<usize>,
        node_limit: Option<usize>,
        edge_limit: Option<usize>,
        search_limit: Option<usize>,
        filters: KnowledgeFilters,
    ) -> Result<KnowledgeResponse, crate::error::AppError> {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self.sessions.is_protected() && !self.index.is_project_open(project).await {
            if let Some(services) = services {
                let prepared = self
                    .prepare_registered_search_session(project, services)
                    .await?;
                if let Some(session) = prepared.short_session() {
                    let root = session.open_project(prepared.owner_project()).await?;
                    let target_scope = scope.as_ref().unwrap_or(&KnowledgeScope::Project);
                    if let Ok(keys) = session.index().keys_for_scope(root, target_scope).await
                        && let Err(error) = session.prepare_index(&keys).await
                    {
                        tracing::warn!("the index of a Search read could not be prepared: {error}");
                    }
                    return Ok(svode_core::index::service::read_project_knowledge(
                        session.index(),
                        root,
                        scope,
                        query,
                        node_offset,
                        edge_offset,
                        node_limit,
                        edge_limit,
                        search_limit,
                        filters,
                    )
                    .await);
                }
                return Ok(svode_core::index::service::read_project_knowledge(
                    &self.index,
                    project,
                    scope,
                    query,
                    node_offset,
                    edge_offset,
                    node_limit,
                    edge_limit,
                    search_limit,
                    filters,
                )
                .await);
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let _ = services;
        Ok(self
            .read_project_knowledge(
                project,
                scope,
                query,
                node_offset,
                edge_offset,
                node_limit,
                edge_limit,
                search_limit,
                filters,
            )
            .await?)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn prepare_registered_search_session(
        &self,
        project: &Path,
        services: svode_core::runtime::session::SharedProjectSessionServices,
    ) -> Result<crate::project_sessions::PreparedLocalMcpRequest, crate::error::AppError> {
        let denied = || crate::error::AppError::PathNotAccessible(project.display().to_string());
        let canonical = project.canonicalize().map_err(|_| denied())?;
        let user_path = svode_core::system_path::user_facing_path(&canonical);
        let target = crate::mcp::context::ActiveProjectContext {
            project_path: user_path.clone(),
            active_space_id: None,
            active_space_path: user_path,
        };
        let claim = self
            .prepare_local_mcp_claim(&target)
            .await
            .map_err(|_| denied())?;
        if claim.is_ephemeral() {
            return Err(denied());
        }
        self.prepare_local_mcp_request(claim, services)
            .await
            .map_err(|_| denied())
    }

    pub async fn repair_space(&self, key: &IndexKey) -> Result<(), IndexUpdateError> {
        let git = detected_cli();
        self.updates
            .repair_space(&self.index, key, git.as_ref())
            .await
    }

    pub async fn repair_project(&self, project: &Path) {
        self.repair_project_with_services(project, None).await;
    }

    pub async fn repair_project_with_services(
        &self,
        project: &Path,
        services: Option<svode_core::runtime::session::SharedProjectSessionServices>,
    ) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self.sessions.is_protected() {
            if !self.index.is_project_open(project).await {
                let Some(services) = services else {
                    return;
                };
                match self
                    .prepare_registered_search_session(project, services)
                    .await
                {
                    Ok(prepared) => {
                        if let Some(session) = prepared.short_session() {
                            let root = match session.open_project(prepared.owner_project()).await {
                                Ok(root) => root,
                                Err(error) => {
                                    tracing::warn!(
                                        "the index session of a project could not open it: {error}"
                                    );
                                    return;
                                }
                            };
                            let git = session.git().cli().ok();
                            for key in session.index().keys_for_project(root).await {
                                if let Err(error) = session
                                    .index_updates()
                                    .repair_space(session.index(), &key, git)
                                    .await
                                {
                                    tracing::warn!(
                                        "project index repair failed for {key:?}: {error}"
                                    );
                                }
                            }
                            return;
                        }
                    }
                    Err(error) => {
                        tracing::warn!("protected project index repair refused: {error}");
                        return;
                    }
                }
            }
        } else if RequestSession::default()
            .repair_index(&self.sessions, &self.index, project)
            .await
        {
            return;
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = services;
            if RequestSession::default()
                .repair_index(&self.sessions, &self.index, project)
                .await
            {
                return;
            }
        }
        let semaphore = Arc::new(Semaphore::new(REINDEX_PARALLELISM));
        let mut tasks = JoinSet::new();
        for key in self.index.keys_for_project(project).await {
            let index = self.index.clone();
            let updates = self.updates.clone();
            let semaphore = semaphore.clone();
            tasks.spawn(async move {
                let _permit = semaphore.acquire_owned().await.ok();
                let git = detected_cli();
                if let Err(error) = updates.repair_space(&index, &key, git.as_ref()).await {
                    tracing::warn!(?key, "project index repair failed: {error}");
                }
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!("project index repair task failed: {error}");
            }
        }
    }

    fn spawn_index_task(&self, host: &impl ProjectHost, key: IndexKey, job: IndexJob) {
        if !self.startup_allows_path(key.project()) {
            return;
        }
        let Ok(work) = host.admit_index_work(key.project()) else {
            return;
        };
        let index = self.index.clone();
        let updates = self.updates.clone();
        let task_key = key.clone();
        let task = tokio::spawn(async move {
            let _work = work;
            let git = detected_cli();
            let result = match job {
                IndexJob::Reconcile(semaphore) => {
                    let Ok(_permit) = semaphore.acquire_owned().await else {
                        return;
                    };
                    updates
                        .reconcile_space(&index, &task_key, git.as_ref())
                        .await
                }
                IndexJob::Rebuild => updates.repair_space(&index, &task_key, git.as_ref()).await,
            };
            if let Err(error) = result {
                tracing::warn!(key = ?task_key, "background index update failed: {error}");
            }
        });
        self.replace_index_task(key, task);
    }

    fn replace_index_task(&self, key: IndexKey, task: JoinHandle<()>) {
        if let Some(previous) = self.index_tasks.lock().unwrap().insert(key, task) {
            previous.abort();
        }
    }

    async fn stop_index_task(&self, key: &IndexKey) {
        let task = self.index_tasks.lock().unwrap().remove(key);
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn stop_project_index_tasks(&self, project: &Path) {
        let stopped = {
            let mut tasks = self.index_tasks.lock().unwrap();
            tasks
                .extract_if(|key, task| {
                    if key.project() == project {
                        task.abort();
                        true
                    } else {
                        false
                    }
                })
                .map(|(_, task)| task)
                .collect::<Vec<_>>()
        };
        for task in stopped {
            let _ = task.await;
        }
    }
}
/// Directories of the Spaces `change` makes ready.
fn change_ready_dirs(project: &Path, change: &SpacesChange) -> Vec<PathBuf> {
    let added = change
        .added
        .iter()
        .filter(|space| space.status == SpaceStatus::Ready)
        .map(|space| &space.folder);
    let ready = change
        .changed
        .iter()
        .filter(|space| space.new == SpaceStatus::Ready)
        .map(|space| &space.folder);
    added
        .chain(ready)
        .map(|folder| project.join(folder))
        .collect()
}

/// Pools whose background tasks stop: departed Spaces and Spaces that are
/// no longer ready.
fn change_departed_keys(project: &Path, change: &SpacesChange) -> Vec<IndexKey> {
    let departed = change.removed.iter().cloned();
    let unready = change
        .changed
        .iter()
        .filter(|space| space.new != SpaceStatus::Ready)
        .map(|space| space.id.clone());
    departed
        .chain(unready)
        .map(|space_id| IndexKey::Space {
            project: project.to_path_buf(),
            space_id,
        })
        .collect()
}

/// Changes the interested views use to follow the project's Space list.
fn space_events(project: &Path, change: &SpacesChange) -> Vec<ProjectSignal> {
    let project_path = system_path::user_facing_path(project);
    let added = change.added.iter().map(|space| ProjectSignal::SpaceAdded {
        project_path: project_path.clone(),
        space_id: space.id.clone(),
        space_path: system_path::user_facing_path(&project.join(&space.folder)),
        status: space.status,
    });
    let removed = change
        .removed
        .iter()
        .map(|space_id| ProjectSignal::SpaceRemoved {
            project_path: project_path.clone(),
            space_id: space_id.clone(),
        });
    let changed = change
        .changed
        .iter()
        .map(|space| ProjectSignal::SpaceStatusChanged {
            project_path: project_path.clone(),
            space_id: space.id.clone(),
            old_status: space.old,
            new_status: space.new,
        });
    removed.chain(added).chain(changed).collect()
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::sync::oneshot;

    use super::*;

    struct DropSignal(Option<oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    fn pending_task() -> (tokio::task::JoinHandle<()>, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        // Created before spawning so an abort before the first poll still
        // signals.
        let signal = DropSignal(Some(sender));
        let task = tokio::spawn(async move {
            let _signal = signal;
            pending::<()>().await;
        });
        (task, receiver)
    }

    #[cfg(unix)]
    #[test]
    fn actor_catalogue_invalidation_uses_repository_source_not_opaque_id() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let first = root.join("first");
        let child = first.join("notes");
        let other = root.join("other");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir(&other).unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let runtime = ProjectRuntime::default();
        runtime
            .served_roots
            .lock()
            .unwrap()
            .extend([first.clone(), child.clone(), other]);
        let evidence = svode_core::actors::resolver::ActorCatalogState::new()
            .mark_repository_dirty(&first)
            .unwrap();
        assert!(evidence.repository_id.starts_with("actor-repo-"));
        let targets = runtime
            .actor_invalidation_signals(&alias, evidence.clone())
            .map(|signal| {
                let Signal::Actors(ActorSignal::CatalogInvalidated {
                    project_path,
                    evidence: actual,
                }) = signal
                else {
                    panic!("wrong signal")
                };
                assert_eq!(actual.repository_id, evidence.repository_id);
                assert_eq!(actual.generation, evidence.generation);
                project_path
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            targets,
            HashSet::from([
                system_path::user_facing_path(&first),
                system_path::user_facing_path(&child)
            ])
        );
    }

    #[tokio::test]
    async fn replacing_and_closing_runtime_tasks_is_owner_scoped() {
        let runtime = ProjectRuntime::default();
        let first_project = PathBuf::from("/first");
        let second_project = PathBuf::from("/second");
        let first_key = IndexKey::Root(first_project.clone());
        let second_key = IndexKey::Root(second_project.clone());

        let (first, first_stopped) = pending_task();
        runtime.replace_index_task(first_key.clone(), first);
        tokio::task::yield_now().await;
        let (replacement, replacement_stopped) = pending_task();
        runtime.replace_index_task(first_key, replacement);
        tokio::task::yield_now().await;
        first_stopped.await.unwrap();

        let (other, mut other_stopped) = pending_task();
        runtime.replace_index_task(second_key, other);
        tokio::task::yield_now().await;
        runtime.stop_project_index_tasks(&first_project).await;
        replacement_stopped.await.unwrap();
        assert!(other_stopped.try_recv().is_err());

        runtime.stop_project_index_tasks(&second_project).await;
        other_stopped.await.unwrap();
    }
}

#[cfg(test)]
#[path = "project_runtime_spaces_tests.rs"]
mod spaces_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "project_runtime_app_tests.rs"]
mod app_tests;
