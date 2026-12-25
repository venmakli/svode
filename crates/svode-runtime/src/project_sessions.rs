//! Short-lived runtime sessions for registered projects without service.
//!
//! An index-backed read of a project that no window has open, by the bridge
//! or by Search of a window, is served by a core `ProjectSession` of that
//! project, with the headless freshness rule: the
//! first read builds or reconciles the pools before it answers, a later one
//! checks them again once the last check is older than a short window. A
//! session starts no watcher, Routine scheduler or run and delivers nothing
//! to windows. Only an index-backed read, an index repair of Search or a
//! Routine write of the project creates it; while it exists, source reads of
//! the bridge get its index dates and managed mutations of the project
//! publish into it.
//!
//! A request picks its runtime once and finishes on it. A session is closed
//! when a window opens its project, after a period without requests and at
//! exit; closing waits a bounded time for the requests still using it.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use svode_core::index::IndexKey;
use svode_core::index::freshness::{IndexFreshness, IndexUnavailable};
use svode_core::index::knowledge::KnowledgeScope;
use svode_core::index::state::IndexRuntimeState;
use svode_core::runtime::session::{ProjectSession, SessionError};
use svode_tools::error::ToolError;
use svode_tools::host::{MutationRuntime, open_index_freshness};
use tokio::sync::{Mutex, OwnedRwLockReadGuard, RwLock};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod protected;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use protected::LocalMcpAdmission;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use protected::{
    AdmittedLocalMcpRequest, AdmittedShortSource, LocalMcpSourceObservation,
    PreparedLocalMcpRequest, ProtectedSessionError,
};

/// Period without requests after which a session is closed. Not a public
/// contract.
pub(crate) const IDLE_CLOSE: Duration = Duration::from_secs(300);

/// Upper bound of waiting for the requests still using a closing session.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

pub struct ProjectSessions {
    inner: Arc<Inner>,
}

struct Inner {
    idle: Duration,
    protected_only: bool,
    sessions: Mutex<HashMap<PathBuf, Arc<Entry>>>,
}

struct Entry {
    // None only for a protected request borrowing the existing served
    // index owner; there is no separate ProjectSession in that case.
    session: Option<Arc<ProjectSession>>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    protected: Option<protected::ProtectedEntry>,
    /// Held shared by every request on the session, exclusively by close.
    in_use: Arc<RwLock<()>>,
    last_use: Arc<StdMutex<Instant>>,
}

/// Use of a session by one request; the session stays open while it lives.
pub struct SessionLease {
    _in_use: OwnedRwLockReadGuard<()>,
    entry: Arc<Entry>,
}

impl Deref for SessionLease {
    type Target = ProjectSession;

    fn deref(&self) -> &ProjectSession {
        // The legacy get_or_create/existing APIs only issue short
        // sessions. A protected served-owner hold is kept opaque.
        self.entry
            .session
            .as_deref()
            .expect("a short-session lease")
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        touch(&self.entry.last_use);
    }
}

fn touch(last_use: &StdMutex<Instant>) {
    *last_use.lock().unwrap_or_else(|error| error.into_inner()) = Instant::now();
}

fn idle_for(last_use: &StdMutex<Instant>) -> Duration {
    last_use
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .elapsed()
}

fn project_key(project: &Path) -> PathBuf {
    std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf())
}

impl Default for ProjectSessions {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectSessions {
    pub fn new() -> Self {
        Self::with_idle(IDLE_CLOSE)
    }

    pub(crate) fn with_idle(idle: Duration) -> Self {
        Self::with_policy(idle, false)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn protected() -> Self {
        Self::with_policy(IDLE_CLOSE, true)
    }

    pub(crate) fn with_policy(idle: Duration, protected_only: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                idle,
                protected_only,
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub(crate) fn is_protected(&self) -> bool {
        self.inner.protected_only
    }

    /// Lease of the session of `project`, if one exists and no window has
    /// the project open in `desktop`.
    pub(crate) async fn existing(
        &self,
        project: &Path,
        desktop: &IndexRuntimeState,
    ) -> Option<SessionLease> {
        if self.is_protected() {
            return None;
        }
        let key = project_key(project);
        let sessions = self.inner.sessions.lock().await;
        if desktop.is_project_open(project).await {
            return None;
        }
        sessions.get(&key).map(|entry| entry.lease())
    }

    /// Lease of the session of `project`, created when none exists; `None`
    /// when a window has the project open in `desktop`. The check runs under
    /// the registry lock, so a session is never created after the window's
    /// handover closed the previous one. A Routine write of a project without
    /// a window publishes into it as well.
    pub async fn get_or_create(
        &self,
        project: &Path,
        desktop: &IndexRuntimeState,
    ) -> Option<SessionLease> {
        if self.is_protected() {
            return None;
        }
        let key = project_key(project);
        let mut sessions = self.inner.sessions.lock().await;
        if desktop.is_project_open(project).await {
            return None;
        }
        if let Some(entry) = sessions.get(&key) {
            return Some(entry.lease());
        }
        let entry = Arc::new(Entry {
            session: Some(Arc::new(ProjectSession::new())),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            protected: None,
            in_use: Arc::new(RwLock::new(())),
            last_use: Arc::new(StdMutex::new(Instant::now())),
        });
        let lease = entry.lease();
        tokio::spawn(close_when_idle(
            Arc::downgrade(&self.inner),
            key.clone(),
            Arc::downgrade(&entry),
        ));
        sessions.insert(key, entry);
        Some(lease)
    }

    /// Closes the session of `project`, if any: a window took the project
    /// over or the project is going away.
    pub async fn close(&self, project: &Path) {
        let _ = self.close_at(&project_key(project)).await;
    }

    /// Protected callers already hold the canonical physical owner root.
    /// Unlike the ordinary bounded close, timeout is not a handover.
    pub(crate) async fn close_at(&self, key: &Path) -> bool {
        let mut sessions = self.inner.sessions.lock().await;
        let Some(entry) = sessions.get(key).cloned() else {
            return true;
        };
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(wait) = entry.begin_protected_close(&self.inner, key) {
            drop(sessions);
            drop(entry);
            return protected::wait_closed(wait).await;
        }
        sessions.remove(key);
        drop(sessions);
        entry.close().await;
        true
    }

    /// Closes every session at exit.
    pub async fn close_all(&self) {
        let _ = self.drain_all().await;
    }

    pub(crate) async fn drain_all(&self) -> bool {
        // The ordinary registry never has a protected entry.
        if !self.is_protected() {
            let entries = std::mem::take(&mut *self.inner.sessions.lock().await);
            for entry in entries.into_values() {
                entry.close().await;
            }
            return true;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        {
            let sessions = self.inner.sessions.lock().await;
            let mut waits = Vec::with_capacity(sessions.len());
            for (key, entry) in sessions.iter() {
                let Some(wait) = entry.begin_protected_close(&self.inner, key) else {
                    return false;
                };
                waits.push(wait);
            }
            drop(sessions);
            let mut closed = true;
            for wait in waits {
                closed &= protected::wait_closed(wait).await;
            }
            closed
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        false
    }

    #[cfg(test)]
    pub(crate) async fn projects(&self) -> Vec<PathBuf> {
        self.inner.sessions.lock().await.keys().cloned().collect()
    }
}

impl Entry {
    /// Taken under the registry lock: a closing entry has already left the
    /// registry, so the shared lock is always free here.
    fn lease(self: &Arc<Self>) -> SessionLease {
        touch(&self.last_use);
        SessionLease {
            entry: self.clone(),
            _in_use: self
                .in_use
                .clone()
                .try_read_owned()
                .expect("a registered session is not being closed"),
        }
    }

    /// Waits a bounded time for the requests still using the session, then
    /// closes its pools and Routine stores. A request that outlives the wait
    /// keeps the session until it finishes; its pools are released with it.
    async fn close(&self) {
        let closed = tokio::time::timeout(CLOSE_WAIT, async {
            let _exclusive = self.in_use.clone().write_owned().await;
            self.session
                .as_ref()
                .expect("ordinary short session")
                .close()
                .await;
        })
        .await;
        if closed.is_err() {
            tracing::warn!("closing the index session of a project without a window timed out");
        }
    }
}

async fn close_when_idle(registry: Weak<Inner>, project: PathBuf, lease: Weak<Entry>) {
    loop {
        let (Some(inner), Some(entry)) = (registry.upgrade(), lease.upgrade()) else {
            return;
        };
        let idle = inner.idle;
        let remaining = idle.saturating_sub(idle_for(&entry.last_use));
        if !remaining.is_zero() {
            drop(entry);
            drop(inner);
            tokio::time::sleep(remaining).await;
            continue;
        }
        let mut sessions = inner.sessions.lock().await;
        if !sessions
            .get(&project)
            .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if entry.protected_closing() {
            return;
        }
        let Ok(_exclusive) = entry.in_use.clone().try_write_owned() else {
            drop(sessions);
            drop(entry);
            drop(inner);
            tokio::time::sleep(idle).await;
            continue;
        };
        if idle_for(&entry.last_use) < idle {
            continue;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if entry.begin_protected_close(&inner, &project).is_some() {
            // The same close owner retains the entry even while resources
            // close. Returning releases this idle observer's guard.
            return;
        }
        sessions.remove(&project);
        drop(sessions);
        entry
            .session
            .as_ref()
            .expect("ordinary short session")
            .close()
            .await;
        return;
    }
}

/// Runtime of one bridge or Search request of a project without a window:
/// the session it picked, once. A request started before a window opens the
/// project finishes on it; one without a session uses the desktop runtime.
#[derive(Default)]
pub struct RequestSession(OnceLock<SessionLease>);

impl RequestSession {
    /// Picks the existing session of the target project, so source reads
    /// get its index dates and managed mutations publish into it. It never
    /// creates one.
    pub async fn attach_existing(
        &self,
        sessions: &ProjectSessions,
        desktop: &IndexRuntimeState,
        project: &Path,
    ) {
        if let Some(lease) = sessions.existing(project, desktop).await {
            let _ = self.0.set(lease);
        }
    }

    /// Prepares the pools of an index-backed read. A project a window has
    /// open reports the pools its runtime keeps; any other one is served by
    /// its session, created on the first index-backed read.
    pub async fn prepare_index(
        &self,
        sessions: &ProjectSessions,
        desktop: &IndexRuntimeState,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> Result<IndexFreshness, ToolError> {
        let Some(session) = self.index_session(sessions, desktop, project).await else {
            return open_index_freshness(desktop, project, scope).await;
        };
        let project = session.open_project(project).await?;
        let keys = session.index().keys_for_scope(project, scope).await?;
        Ok(session.prepare_index(&keys).await?)
    }

    pub(crate) async fn prepare_session_search(
        session: &ProjectSession,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> Result<(PathBuf, Option<IndexUnavailable>), SessionError> {
        let project = session.open_project(project).await?;
        // The snapshot read reports unavailable Spaces itself. A failed
        // refresh of a ready Space also needs its preparation diagnostic.
        let error = match session.index().keys_for_scope(project, scope).await {
            Ok(keys) => session.prepare_index(&keys).await.err(),
            Err(_) => None,
        };
        Ok((project.to_path_buf(), error))
    }

    /// Prepares an index read of Search and returns the Project path it
    /// reads. A project a window has open is read from its runtime as it
    /// is; any other one from its session, picked as for a bridge read,
    /// once the session checked the pools of `scope`. A Space or pool that
    /// cannot be prepared is reported by the read itself, as in a window.
    pub async fn prepare_search(
        &self,
        sessions: &ProjectSessions,
        desktop: &IndexRuntimeState,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> Result<(PathBuf, Option<IndexUnavailable>), SessionError> {
        let Some(session) = self.index_session(sessions, desktop, project).await else {
            return Ok((project.to_path_buf(), None));
        };
        Self::prepare_session_search(&session, project, scope).await
    }

    /// Rebuilds every pool of a project no window has open in its session,
    /// as Search repairs the index of a window runtime. `false` when a
    /// window has the project open: its runtime repairs it.
    pub async fn repair_index(
        &self,
        sessions: &ProjectSessions,
        desktop: &IndexRuntimeState,
        project: &Path,
    ) -> bool {
        let Some(session) = self.index_session(sessions, desktop, project).await else {
            return false;
        };
        let project = match session.open_project(project).await {
            Ok(project) => project,
            Err(error) => {
                tracing::warn!("the index session of a project could not open it: {error}");
                return true;
            }
        };
        for key in session.index().keys_for_project(project).await {
            if let Err(error) = session.repair_index_for_read(&key).await {
                tracing::warn!("project index repair failed for {key:?}: {error}");
            }
        }
        true
    }

    /// Session of an index-backed request: the one it already picked, or
    /// the session of a project no window has open, created on its first
    /// index-backed read; `None` when a window has the project open.
    async fn index_session(
        &self,
        sessions: &ProjectSessions,
        desktop: &IndexRuntimeState,
        project: &Path,
    ) -> Option<&SessionLease> {
        if let Some(session) = self.0.get() {
            return Some(session);
        }
        let lease = sessions.get_or_create(project, desktop).await?;
        Some(self.0.get_or_init(|| lease))
    }

    /// Brings the session pools a managed mutation publishes into in line
    /// with the files, as a headless session does. The desktop runtime of an
    /// open project is kept current by its watcher.
    pub async fn prepare_mutation(&self, paths: &[PathBuf]) {
        if let Some(session) = self.0.get()
            && let Err(error) = session.prepare_mutation(paths).await
        {
            tracing::warn!("the index a mutation publishes into could not be prepared: {error}");
        }
    }

    /// Index state the request reads from.
    pub fn selected_index<'a>(&'a self, desktop: &'a IndexRuntimeState) -> &'a IndexRuntimeState {
        self.0.get().map_or(desktop, |session| session.index())
    }

    /// Runtime a managed mutation of the request publishes into.
    pub fn mutation_runtime<'a>(&'a self, desktop: MutationRuntime<'a>) -> MutationRuntime<'a> {
        match self.0.get() {
            Some(session) => MutationRuntime {
                index: session.index(),
                updates: session.index_updates(),
                nonces: session.nonces(),
            },
            None => desktop,
        }
    }

    /// Open pool of a read target; the request never creates one here.
    pub async fn index_pool(
        &self,
        desktop: &IndexRuntimeState,
        key: &IndexKey,
        space_path: &Path,
    ) -> Option<SqlitePool> {
        let index = self.selected_index(desktop);
        if let Some(pool) = index.existing_pool(key).await {
            return Some(pool);
        }
        let fallback = index.key_for_space_dir(space_path).await?;
        index.existing_pool(&fallback).await
    }
}

#[cfg(test)]
#[path = "project_sessions_tests.rs"]
mod tests;
