//! Prepared local MCP request selection. The ordinary short-session map,
//! Entry and close owner remain the only holders of a short index session.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use svode_core::index::freshness::{IndexPreparation, IndexUnavailable};
use svode_core::index::{CurrentShortSourceGuard, IndexError};
use svode_core::routines::store_state::RoutineStoreState;
use svode_core::runtime::session::SharedProjectSessionServices;
use tokio::sync::watch;

use crate::RuntimeError;
use crate::identity::ProjectAddress;
use crate::lifecycle::{Lifecycle, WorkLease};
use crate::local::ProjectStartupError;
use crate::mcp::context::ActiveProjectContext;
use crate::project_runtime::{PreparedLocalMcpClaim, ProjectRuntime, StartupGate};

#[derive(Debug, thiserror::Error)]
pub enum ProtectedSessionError {
    #[error(transparent)]
    Source(#[from] ProjectStartupError),
    #[error("The exact protected short-session owner is unavailable")]
    Unavailable,
    #[error("The local MCP operation was not admitted: {0:?}")]
    Work(RuntimeError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    IndexUnavailable(#[from] IndexUnavailable),
    #[error(transparent)]
    Session(#[from] SessionError),
}

pub(super) struct ProtectedEntry {
    claim: Arc<PreparedLocalMcpClaim>,
    services: SharedProjectSessionServices,
    routines: Arc<RoutineStoreState>,
    // A served request observes and retains these exact index handles,
    // never another ProjectSession or close owner for the served pools.
    served_index: Option<IndexRuntimeState>,
    closing: AtomicBool,
    closed: watch::Sender<bool>,
}

/// A request's frozen target and actual owner-root lease, before Work or
/// operation admission. The embedded RequestSession uses the same Entry
/// and SessionLease as the ordinary short owner; its operational methods
/// are deliberately not exposed by this prepared observation.
pub struct PreparedLocalMcpRequest {
    claim: Arc<PreparedLocalMcpClaim>,
    request: RequestSession,
}

impl PreparedLocalMcpRequest {
    fn lease(&self) -> &SessionLease {
        self.request
            .0
            .get()
            .expect("prepared request has a selected lease")
    }

    pub fn target(&self) -> &ActiveProjectContext {
        self.claim.target()
    }

    pub fn owner_project(&self) -> &Path {
        self.claim.owner_project()
    }

    pub(crate) fn claim(&self) -> &PreparedLocalMcpClaim {
        &self.claim
    }

    pub(crate) fn closing(&self) -> bool {
        self.lease().entry.protected_closing()
    }

    pub(crate) fn protects_retirement(&self, path: &Path) -> bool {
        self.claim.protects_retirement(path)
    }

    pub fn uses_served_index(&self) -> bool {
        self.lease().entry.session.is_none()
    }

    pub(crate) fn short_session(&self) -> Option<&ProjectSession> {
        self.lease().entry.session.as_deref()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn same_entry(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.lease().entry, &other.lease().entry)
    }

    pub fn shares_services(
        &self,
        runtime: &ProjectRuntime,
        services: &SharedProjectSessionServices,
    ) -> bool {
        let entry = &self.lease().entry;
        entry.protected.as_ref().is_some_and(|protected| {
            protected.services.same_owner(services)
                && Arc::ptr_eq(&protected.routines, runtime.routines())
                && protected.served_index.as_ref().is_none_or(|index| {
                    Arc::ptr_eq(&index.pools, &runtime.index().pools)
                        && Arc::ptr_eq(&index.spaces_cache, &runtime.index().spaces_cache)
                })
        }) && entry
            .session
            .as_ref()
            .is_none_or(|session| session.shares_services(runtime.routines(), services))
    }
}

/// Opaque custody of one admitted ordinary operation. Move this exact
/// value into the actual accepted task, never retain only its reply waiter.
/// The WorkEntry also retains the same request; neither is a second lease.
pub struct AdmittedLocalMcpRequest {
    request: Arc<PreparedLocalMcpRequest>,
    work: WorkLease,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    managed_origin: Option<(
        crate::project_runtime::ManagedAgentOrigin,
        svode_core::git::version_context::VersionWork,
    )>,
}

impl AdmittedLocalMcpRequest {
    pub fn target(&self) -> &ActiveProjectContext {
        self.request.target()
    }

    pub fn owner_project(&self) -> &Path {
        self.request.owner_project()
    }

    pub fn uses_served_index(&self) -> bool {
        self.request.uses_served_index()
    }

    /// Resolve a public key against the original admitted candidate.
    /// This is observational; operational use still needs the live guard.
    pub fn current_requested_source(
        &self,
        key: &IndexKey,
    ) -> Result<(IndexKey, PathBuf), ProtectedSessionError> {
        Ok(self.request.claim.current_requested_source(key)?)
    }

    pub fn requested_keys(&self) -> Vec<IndexKey> {
        self.request.claim.requested_keys()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn managed_origin(
        &self,
    ) -> Option<(
        &crate::project_runtime::ManagedAgentOrigin,
        &svode_core::git::version_context::VersionWork,
    )> {
        self.managed_origin
            .as_ref()
            .map(|(origin, work)| (origin, work))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn bind_managed_origin(
        &mut self,
        origin: crate::project_runtime::ManagedAgentOrigin,
        work: svode_core::git::version_context::VersionWork,
    ) {
        debug_assert!(self.managed_origin.is_none());
        self.managed_origin = Some((origin, work));
    }

    pub(crate) fn prepared(&self) -> &PreparedLocalMcpRequest {
        &self.request
    }

    pub(crate) fn matches_work(&self, lifecycle: &Lifecycle) -> bool {
        lifecycle.matches_local_mcp_work(&self.work, &self.request)
    }
}

/// Result of the current admitted source observation. Its key and
/// freshness identify what was read, not a reusable operation credential.
pub struct LocalMcpSourceObservation {
    pub key: IndexKey,
    pub space_dir: PathBuf,
    pub freshness: IndexFreshness,
}

pub struct AdmittedShortSource<'a> {
    runtime: &'a ProjectRuntime,
    lifecycle: &'a Lifecycle,
    request: &'a AdmittedLocalMcpRequest,
    index: &'a IndexRuntimeState,
    requested: Option<IndexKey>,
    key: IndexKey,
    dir: PathBuf,
    storage: same_file::Handle,
}

impl AdmittedShortSource<'_> {
    fn storage_identity(dir: &Path) -> Result<same_file::Handle, IndexError> {
        let storage = dir.join(".svode");
        if !std::fs::symlink_metadata(&storage)?.is_dir() {
            return Err(IndexError::Index(
                "Current short storage is not a directory".into(),
            ));
        }
        Ok(same_file::Handle::from_path(storage)?)
    }

    async fn recheck_current(&self) -> Result<(), ProtectedSessionError> {
        self.runtime
            .recheck_admitted_local_mcp_request(self.lifecycle, self.request)
            .await?;
        let claim = self.request.prepared().claim();
        let observed = match &self.requested {
            Some(key) => claim.current_requested_source(key)?,
            None => claim.current_active_source()?,
        };
        if observed != (self.key.clone(), self.dir.clone()) {
            return Err(ProtectedSessionError::Unavailable);
        }
        // Verify that this exact selected cache still resolves the one
        // physical ready source of the original request, never a different
        // child or a key supplied by the caller.
        let key = self
            .index
            .key_for_project_space_id(
                self.key.project(),
                IndexRuntimeState::space_id_for_key(&self.key).as_deref(),
            )
            .await?;
        if key != self.key
            || !self.index.is_project_open(self.key.project()).await
            || self.index.dir_for_key(&key).await? != self.dir
            || Self::storage_identity(&self.dir)? != self.storage
        {
            return Err(ProtectedSessionError::Unavailable);
        }
        self.runtime
            .recheck_admitted_local_mcp_request(self.lifecycle, self.request)
            .await
    }
}

impl CurrentShortSourceGuard for AdmittedShortSource<'_> {
    fn key(&self) -> &IndexKey {
        &self.key
    }

    fn space_dir(&self) -> &Path {
        &self.dir
    }

    fn recheck(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), IndexError>> + Send + '_>>
    {
        Box::pin(async move {
            self.recheck_current()
                .await
                .map_err(|error| IndexError::Index(error.to_string()))
        })
    }
}

impl ProjectRuntime {
    /// Current read/index preparation of the actual admitted target. The
    /// Work retains this same protected entry/claim while all effects
    /// finish, including a close that is waiting on the request.
    pub async fn prepare_admitted_local_mcp_source(
        &self,
        lifecycle: &Lifecycle,
        request: &AdmittedLocalMcpRequest,
    ) -> Result<LocalMcpSourceObservation, ProtectedSessionError> {
        self.prepare_admitted_local_mcp_key(lifecycle, request, None)
            .await
    }

    /// Bind the retained short cache (not an index pool or store). This
    /// is an actual admitted source operation, not a new request/session.
    pub async fn bind_admitted_local_mcp_cache<'a>(
        &'a self,
        lifecycle: &Lifecycle,
        request: &'a AdmittedLocalMcpRequest,
    ) -> Result<MutationRuntime<'a>, ProtectedSessionError> {
        self.recheck_admitted_local_mcp_request(lifecycle, request)
            .await?;
        if let Some(session) = &request.prepared().lease().entry.session {
            session.open_project(request.owner_project()).await?;
        }
        self.recheck_admitted_local_mcp_request(lifecycle, request)
            .await?;
        let entry = &request.prepared().lease().entry;
        Ok(match &entry.session {
            Some(session) => MutationRuntime {
                index: session.index(),
                updates: session.index_updates(),
                nonces: session.nonces(),
            },
            None => MutationRuntime {
                index: self.index(),
                updates: self.index_updates(),
                nonces: &entry
                    .protected
                    .as_ref()
                    .ok_or(ProtectedSessionError::Unavailable)?
                    .services
                    .nonces,
            },
        })
    }

    /// Same guarded source preparation for an explicitly addressed ready
    /// Space of the frozen project. The request supplies no claim or source
    /// identity; both are re-observed from its original snapshot.
    pub async fn prepare_admitted_local_mcp_key(
        &self,
        lifecycle: &Lifecycle,
        request: &AdmittedLocalMcpRequest,
        requested: Option<IndexKey>,
    ) -> Result<LocalMcpSourceObservation, ProtectedSessionError> {
        let source = self
            .guard_admitted_local_mcp_key(lifecycle, request, requested)
            .await?;
        self.prepare_guarded_local_mcp_source(&source, IndexPreparation::Read)
            .await
    }

    /// Retain the original physical source of the admitted call. Preparation
    /// and subsequent mutation publication must borrow this same observation,
    /// never adopt a source by resolving a new raw path after a wait.
    pub async fn guard_admitted_local_mcp_key<'a>(
        &'a self,
        lifecycle: &'a Lifecycle,
        request: &'a AdmittedLocalMcpRequest,
        requested: Option<IndexKey>,
    ) -> Result<AdmittedShortSource<'a>, ProtectedSessionError> {
        self.recheck_admitted_local_mcp_request(lifecycle, request)
            .await?;
        let prepared = request.prepared();
        let (key, dir) = match &requested {
            Some(key) => prepared.claim().current_requested_source(key)?,
            None => prepared.claim().current_active_source()?,
        };
        // Capture storage identity before the potentially awaited short
        // cache binding; never adopt a replacement seen only afterwards.
        let storage = AdmittedShortSource::storage_identity(&dir)?;
        let entry = &prepared.lease().entry;
        let protected = entry
            .protected
            .as_ref()
            .ok_or(ProtectedSessionError::Unavailable)?;
        let index = match &entry.session {
            Some(session) => {
                // Binding reads the actual owner cache only; no index or
                // operational store is opened until the narrow guard below.
                session.open_project(prepared.owner_project()).await?;
                self.recheck_admitted_local_mcp_request(lifecycle, request)
                    .await?;
                session.index()
            }
            None => protected
                .served_index
                .as_ref()
                .ok_or(ProtectedSessionError::Unavailable)?,
        };
        let source = AdmittedShortSource {
            runtime: self,
            lifecycle,
            request,
            index,
            requested,
            key,
            dir,
            storage,
        };
        source.recheck_current().await?;
        Ok(source)
    }

    pub async fn prepare_guarded_local_mcp_source(
        &self,
        source: &AdmittedShortSource<'_>,
        preparation: IndexPreparation,
    ) -> Result<LocalMcpSourceObservation, ProtectedSessionError> {
        if !std::ptr::eq(self, source.runtime) {
            return Err(ProtectedSessionError::Unavailable);
        }
        source.recheck_current().await?;
        let entry = &source.request.prepared().lease().entry;
        let freshness = match &entry.session {
            Some(session) => {
                Box::pin(session.prepare_current_short_source(source, preparation)).await?
            }
            // A served read observes current freshness of its existing
            // index, with no short pool or competing ordinary verification.
            None => {
                source
                    .index
                    .freshness(std::slice::from_ref(&source.key))
                    .await?
            }
        };
        source.recheck_current().await?;
        Ok(LocalMcpSourceObservation {
            key: source.key.clone(),
            space_dir: source.dir.clone(),
            freshness,
        })
    }
}

/// Lifetime-bound evidence of the actual protected map entry. Only this
/// owner constructs it under the map lock; Lifecycle cannot admit a bare
/// path/flag/Host address as local MCP Work.
pub(crate) struct LocalMcpAdmission<'a> {
    runtime: &'a ProjectRuntime,
    sessions: &'a HashMap<PathBuf, Arc<Entry>>,
    request: &'a Arc<PreparedLocalMcpRequest>,
    services: &'a SharedProjectSessionServices,
    served: bool,
}

impl LocalMcpAdmission<'_> {
    pub(crate) fn matches_gate(&self, gate: &Arc<StartupGate>) -> bool {
        self.runtime.is_exact_startup_gate(gate)
    }

    pub(crate) fn request(&self) -> &Arc<PreparedLocalMcpRequest> {
        self.request
    }

    pub(crate) fn recheck(&self) -> Result<Option<ProjectAddress>, ProtectedSessionError> {
        // Admission uniquely requires a non-closing generation. A live
        // already admitted task may still finish while close drains it.
        if self.request.closing() {
            return Err(ProtectedSessionError::Unavailable);
        }
        recheck_selected_entry(
            self.runtime,
            self.sessions,
            self.request,
            self.served,
            self.services,
        )?;
        let project = self.request.claim.registered_address()?;
        if project.is_none() != self.request.claim.is_ephemeral() {
            return Err(ProtectedSessionError::Unavailable);
        }
        Ok(project)
    }
}

fn recheck_selected_entry(
    runtime: &ProjectRuntime,
    sessions: &HashMap<PathBuf, Arc<Entry>>,
    request: &PreparedLocalMcpRequest,
    served: bool,
    services: &SharedProjectSessionServices,
) -> Result<(), ProtectedSessionError> {
    let entry = &request.lease().entry;
    let protected = entry
        .protected
        .as_ref()
        .ok_or(ProtectedSessionError::Unavailable)?;
    if !sessions
        .get(request.owner_project())
        .is_some_and(|current| Arc::ptr_eq(current, entry))
        || served != request.uses_served_index()
        || !protected.claim.same_owner_generation(&request.claim)
        || !request.shares_services(runtime, services)
    {
        return Err(ProtectedSessionError::Unavailable);
    }
    runtime.recheck_local_mcp_cache_claim(&protected.claim)?;
    runtime.recheck_local_mcp_claim(&request.claim)?;
    Ok(())
}

impl ProjectSessions {
    /// Called under the exact owner-root lifecycle gate. Re-observe the
    /// claim after waiting for the actual short-session map and keep the
    /// original target independently of the serving key.
    pub(crate) async fn prepare_protected(
        &self,
        runtime: &ProjectRuntime,
        claim: PreparedLocalMcpClaim,
        services: SharedProjectSessionServices,
        served: bool,
    ) -> Result<PreparedLocalMcpRequest, ProtectedSessionError> {
        if !self.is_protected() || !Arc::ptr_eq(&self.inner, &runtime.sessions().inner) {
            return Err(ProtectedSessionError::Unavailable);
        }
        let claim = Arc::new(claim);
        let key = claim.owner_project().to_path_buf();
        let mut sessions = self.inner.sessions.lock().await;
        runtime.recheck_local_mcp_claim(&claim)?;
        let entry = if let Some(entry) = sessions.get(&key) {
            let protected = entry
                .protected
                .as_ref()
                .ok_or(ProtectedSessionError::Unavailable)?;
            if protected.closing.load(Ordering::Acquire)
                || !protected.claim.same_owner_generation(&claim)
                || !protected.services.same_owner(&services)
                || entry.session.is_none() != served
                || entry
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.shares_services(runtime.routines(), &services))
            {
                return Err(ProtectedSessionError::Unavailable);
            }
            if let Err(error) = runtime.recheck_local_mcp_cache_claim(&protected.claim) {
                let _ = entry.begin_protected_close(&self.inner, &key);
                return Err(error.into());
            }
            entry.clone()
        } else {
            let entry = Arc::new(Entry {
                session: (!served).then(|| {
                    Arc::new(ProjectSession::with_shared_services(
                        runtime.routines().clone(),
                        services.clone(),
                    ))
                }),
                protected: Some(ProtectedEntry {
                    claim: claim.clone(),
                    services,
                    routines: runtime.routines().clone(),
                    served_index: served.then(|| runtime.index().clone()),
                    closing: AtomicBool::new(false),
                    closed: watch::channel(false).0,
                }),
                in_use: Arc::new(RwLock::new(())),
                last_use: Arc::new(StdMutex::new(Instant::now())),
            });
            sessions.insert(key.clone(), entry.clone());
            tokio::spawn(close_when_idle(
                Arc::downgrade(&self.inner),
                key.clone(),
                Arc::downgrade(&entry),
            ));
            entry
        };
        let lease = entry.lease();
        let request = PreparedLocalMcpRequest {
            claim,
            request: RequestSession(OnceLock::from(lease)),
        };
        if let Err(error) = runtime.recheck_local_mcp_claim(&request.claim) {
            let _ = entry.begin_protected_close(&self.inner, &key);
            return Err(error.into());
        }
        Ok(request)
    }

    /// The lifecycle gate is already held by the owner root. Keep the
    /// same entry non-closing through the synchronous Lifecycle admission,
    /// with no state lock held across an await.
    pub(crate) async fn admit_protected(
        &self,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        request: PreparedLocalMcpRequest,
        services: SharedProjectSessionServices,
        served: bool,
    ) -> Result<AdmittedLocalMcpRequest, ProtectedSessionError> {
        if !self.is_protected() || !Arc::ptr_eq(&self.inner, &runtime.sessions().inner) {
            return Err(ProtectedSessionError::Unavailable);
        }
        let request = Arc::new(request);
        let sessions = self.inner.sessions.lock().await;
        let admission = LocalMcpAdmission {
            runtime,
            sessions: &sessions,
            request: &request,
            services: &services,
            served,
        };
        let work = lifecycle.admit_local_mcp_work(&admission)?;
        drop(sessions);
        Ok(AdmittedLocalMcpRequest {
            request,
            work,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            managed_origin: None,
        })
    }

    pub(crate) async fn recheck_protected(
        &self,
        runtime: &ProjectRuntime,
        request: &PreparedLocalMcpRequest,
        served: bool,
    ) -> Result<(), ProtectedSessionError> {
        if !Arc::ptr_eq(&self.inner, &runtime.sessions().inner) {
            return Err(ProtectedSessionError::Unavailable);
        }
        let sessions = self.inner.sessions.lock().await;
        let protected = request
            .lease()
            .entry
            .protected
            .as_ref()
            .ok_or(ProtectedSessionError::Unavailable)?;
        // A retained request can finish even after close was requested;
        // the exact map generation stays held until its actual end.
        recheck_selected_entry(runtime, &sessions, request, served, &protected.services)
    }
}

impl Entry {
    pub(super) fn protected_closing(&self) -> bool {
        self.protected
            .as_ref()
            .is_some_and(|protected| protected.closing.load(Ordering::Acquire))
    }

    /// Starts the sole actual closer under the registry lock. A bounded
    /// waiter may time out or be cancelled; it never cancels this close or
    /// removes the physical source's entry early.
    pub(super) fn begin_protected_close(
        self: &Arc<Self>,
        inner: &Arc<Inner>,
        key: &Path,
    ) -> Option<watch::Receiver<bool>> {
        let protected = self.protected.as_ref()?;
        let wait = protected.closed.subscribe();
        if !protected.closing.swap(true, Ordering::AcqRel) {
            let inner = inner.clone();
            let entry = self.clone();
            let key = key.to_path_buf();
            let completed = protected.closed.clone();
            tokio::spawn(async move {
                let exclusive = entry.in_use.clone().write_owned().await;
                if let Some(session) = &entry.session {
                    session.close().await;
                }
                let mut sessions = inner.sessions.lock().await;
                if sessions
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &entry))
                {
                    sessions.remove(&key);
                }
                drop(sessions);
                drop(exclusive);
                drop(entry);
                completed.send_replace(true);
            });
        }
        Some(wait)
    }
}

pub(super) async fn wait_closed(mut wait: watch::Receiver<bool>) -> bool {
    let closed = tokio::time::timeout(CLOSE_WAIT, async move {
        wait.wait_for(|closed| *closed).await.is_ok()
    })
    .await
    .unwrap_or(false);
    if !closed {
        tracing::warn!("protected short-session close is still draining");
    }
    closed
}

#[cfg(all(test, unix))]
mod tests;
