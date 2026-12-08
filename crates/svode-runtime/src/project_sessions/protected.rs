//! Prepared local MCP request selection. The ordinary short-session map,
//! Entry and close owner remain the only holders of a short index session.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use svode_core::routines::store_state::RoutineStoreState;
use svode_core::runtime::session::SharedProjectSessionServices;
use tokio::sync::watch;

use crate::local::RoutineDiscoveryError;
use crate::mcp::context::ActiveProjectContext;
use crate::project_runtime::{PreparedLocalMcpClaim, ProjectRuntime};

#[derive(Debug, thiserror::Error)]
pub enum ProtectedSessionError {
    #[error(transparent)]
    Source(#[from] RoutineDiscoveryError),
    #[error("The exact protected short-session owner is unavailable")]
    Unavailable,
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

    pub fn uses_served_index(&self) -> bool {
        self.lease().entry.session.is_none()
    }

    #[cfg(test)]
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
            if let Err(error) = runtime.recheck_local_mcp_claim(&protected.claim) {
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
            || !request.shares_services(runtime, &protected.services)
        {
            return Err(ProtectedSessionError::Unavailable);
        }
        // A retained request can finish even after close was requested;
        // the exact map generation stays held until its actual end.
        runtime.recheck_local_mcp_claim(&request.claim)?;
        runtime.recheck_local_mcp_claim(&protected.claim)?;
        Ok(())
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

#[cfg(test)]
mod tests;
