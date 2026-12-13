//! Placement and opening of a project selected by its issued address.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use svode_core::index::resolver::SpaceStatus;
use svode_core::storage::lfs::LfsState;
use svode_runtime::RuntimeError;
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::projects::{EnterProjectResult, ProjectWindowRequest, SpaceInfo};
use tauri::{AppHandle, Manager};

use crate::app_windows::{self, WindowBinding, WindowView};
use crate::runtime::copy_address::project_key;

use super::{RemoteProject, RemoteRoutes, status::ConnectionFailure};

pub(crate) type CopyConnector = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<ChannelClient, ConnectionFailure>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(super) struct CopySource {
    pub(super) address: ProjectAddress,
    pub(super) connect: CopyConnector,
    prepared: Option<Arc<PreparedState>>,
}

static NEXT_COPY_ATTEMPT: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::runtime) struct CopyOpenResult {
    #[serde(flatten)]
    result: EnterProjectResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    copy_session: Option<u64>,
}

impl CopyOpenResult {
    fn other_window() -> Self {
        Self {
            result: EnterProjectResult::OtherWindow,
            copy_session: None,
        }
    }
}

impl RemoteRoutes {
    pub(super) fn begin_copy_opening(&self, label: &str) -> u64 {
        let attempt = NEXT_COPY_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        self.copy_attempts
            .lock()
            .unwrap()
            .insert(label.to_owned(), attempt);
        attempt
    }

    pub(super) fn finish_copy_opening<T>(
        &self,
        label: &str,
        attempt: u64,
        finish: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut attempts = self.copy_attempts.lock().unwrap();
        if self.client_exiting.load(Ordering::SeqCst) || attempts.get(label) != Some(&attempt) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        attempts.remove(label);
        finish()
    }

    pub(crate) fn cancel_copy_opening(&self, label: &str) {
        self.copy_attempts.lock().unwrap().remove(label);
    }

    #[cfg(test)]
    pub(crate) fn prepare_copy(&self, address: ProjectAddress, connect: CopyConnector) -> String {
        self.register_copy(CopySource {
            address,
            connect,
            prepared: None,
        })
    }

    fn register_copy(&self, source: CopySource) -> String {
        let key = project_key(&source.address);
        self.copies.lock().unwrap().insert(key.clone(), source);
        key
    }

    /// A live authenticated channel is handed over once. The dialog keeps a
    /// lease on an unconsumed channel and releases it on cancel or timeout.
    /// Only a claimed copy may use the join-only reconnect connector.
    pub(crate) fn prepare_authenticated_copy(
        &self,
        address: ProjectAddress,
        channel: ChannelClient,
        reconnect: CopyConnector,
    ) -> (String, PreparedCopy) {
        let ready = Arc::new(PreparedState {
            channel: std::sync::Mutex::new(PreparedChannel::Waiting(Box::new(channel))),
            taken: tokio::sync::Notify::new(),
        });
        let source = ready.clone();
        let key = self.register_copy(CopySource {
            address,
            connect: Arc::new(move || match source.claim() {
                Ok(Some(channel)) => Box::pin(std::future::ready(Ok(channel))),
                Ok(None) => reconnect(),
                Err(error) => Box::pin(std::future::ready(Err(error.into()))),
            }),
            prepared: Some(ready.clone()),
        });
        (key, PreparedCopy(ready))
    }

    pub(in crate::runtime) fn forget_copy(&self, key: &str) {
        self.copies.lock().unwrap().remove(key);
        self.release_project(key);
    }

    fn copy_source(&self, key: &str) -> Result<CopySource, RuntimeError> {
        let suspended = self.suspended_machines.lock().unwrap();
        let source = self
            .copies
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        if suspended.contains_key(&source.address.machine_id) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        Ok(source)
    }

    pub(in crate::runtime) fn project_copy(
        &self,
        key: &str,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        // Explicit host-registry operations (including removal) may own a
        // freshly prepared authenticated connection.
        Ok(Arc::new(RemoteProject::external(self.copy_source(key)?)))
    }

    pub(in crate::runtime) fn passive_project_copy(
        &self,
        key: &str,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let source = self.copy_source(key)?;
        // A passive Home read must not consume the channel that the explicit
        // project selection is about to hand to its window.
        if source.prepared.as_ref().is_some_and(|prepared| {
            matches!(
                *prepared.channel.lock().unwrap(),
                PreparedChannel::Waiting(_)
            )
        }) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        Ok(Arc::new(RemoteProject::external(source)))
    }

    /// Session-only join does not activate or register an artifact copy.
    pub(super) fn joined_session_copy(
        &self,
        address: ProjectAddress,
        connect: CopyConnector,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        self.with_machine_active(address.machine_id, || {
            Ok(Arc::new(RemoteProject::external(CopySource {
                address,
                connect,
                prepared: None,
            })))
        })
    }

    pub(super) async fn route_for_open(
        &self,
        label: &str,
        key: &str,
        unchanged: bool,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let source = self.copy_source(key)?;
        if unchanged
            && let Some(active) = self.window(label).filter(|active| active.root_key() == key)
        {
            // An explicit re-selection may carry a fresh authenticated
            // channel even though the window still owns exactly this copy.
            // Repair the existing route, retaining its interests, session
            // bindings and copy-session fence.
            if let Some(prepared) = source.prepared
                && let Ok(Some(channel)) = prepared.claim()
            {
                active.restore_channel(channel).await?;
            }
            return Ok(active);
        }
        Ok(Arc::new(RemoteProject::external(source)))
    }
}

enum PreparedChannel {
    Waiting(Box<ChannelClient>),
    Claimed,
    Cancelled,
}

struct PreparedState {
    channel: std::sync::Mutex<PreparedChannel>,
    taken: tokio::sync::Notify,
}

impl PreparedState {
    /// Only the first explicit consumer takes the authenticated channel.
    /// Claimed sources may subsequently use the strict reconnect connector.
    fn claim(&self) -> Result<Option<ChannelClient>, ChannelError> {
        let mut state = self.channel.lock().unwrap();
        match std::mem::replace(&mut *state, PreparedChannel::Claimed) {
            PreparedChannel::Waiting(channel) => {
                self.taken.notify_one();
                Ok(Some(*channel))
            }
            PreparedChannel::Claimed => Ok(None),
            PreparedChannel::Cancelled => {
                *state = PreparedChannel::Cancelled;
                Err(ChannelError::Closed)
            }
        }
    }
}

pub(crate) struct PreparedCopy(Arc<PreparedState>);

impl PreparedCopy {
    pub(crate) async fn taken(&self) {
        self.0.taken.notified().await;
    }
}

impl Drop for PreparedCopy {
    fn drop(&mut self) {
        let mut state = self.0.channel.lock().unwrap();
        if matches!(*state, PreparedChannel::Waiting(_)) {
            *state = PreparedChannel::Cancelled;
        }
    }
}

pub(in crate::runtime) async fn open_copy(
    app: &AppHandle,
    label: &str,
    key: &str,
) -> Result<CopyOpenResult, RuntimeError> {
    let _topology = crate::native_quit::topology_change(app)?;
    let routes = app.state::<RemoteRoutes>();
    app.state::<crate::ssh::catalog::MachineCatalog>()
        .saved_project(key)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let attempt = routes.begin_copy_opening(label);
    let binding = app_windows::window_binding(app, label, key);
    match &binding {
        WindowBinding::OtherWindow(owner) => {
            // An explicit selection can also reach an existing project
            // window. Consume the handoff there before focusing it; an
            // ordinary focus with no prepared channel does not reconnect.
            let restored = routes.route_for_open(owner, key, true).await;
            return routes.finish_copy_opening(label, attempt, || {
                restored?;
                app_windows::hand_off_to_project_window(app, owner, &ProjectWindowRequest::Focus)?;
                Ok(CopyOpenResult::other_window())
            });
        }
        WindowBinding::Unchanged | WindowBinding::Bound { .. } => {}
    }
    // The handshake and all initial reads go to the selected host first.
    let opened = async {
        let route = routes
            .route_for_open(label, key, matches!(binding, WindowBinding::Unchanged))
            .await?;
        let config = route.config().await?;
        Ok::<_, RuntimeError>((route, config))
    }
    .await;
    routes.finish_copy_opening(label, attempt, || {
        let (route, config) = opened?;
        routes.with_machine_active(route.address.machine_id, || {
            app.state::<crate::ssh::catalog::MachineCatalog>()
                .saved_project(key)
                .map_err(|_| RuntimeError::AddressDenied)?;
            let project = project_snapshot(key, &config);
            if app.get_webview_window(label).is_none() {
                return Err(RuntimeError::RuntimeUnavailable);
            }
            match app_windows::bind_window_project(app, label, key, WindowView::Project) {
                WindowBinding::OtherWindow(owner) => {
                    app_windows::hand_off_to_project_window(
                        app,
                        &owner,
                        &ProjectWindowRequest::Focus,
                    )?;
                    return Ok(CopyOpenResult::other_window());
                }
                WindowBinding::Bound { .. } | WindowBinding::Unchanged => {}
            }
            if !routes.current(label, &route) {
                let active = app.state::<crate::mcp::active::ActiveProjectState>();
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                if routes.is_client_only() {
                    app_windows::invalidate_prepared_active_context(app, label);
                } else {
                    active.clear_window(label);
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                active.clear_window(label);
                routes.bind(label, route.clone());
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                super::local::schedule_active_context_publication(app);
                route.relay(app, label);
            }

            Ok(CopyOpenResult {
                result: EnterProjectResult::Opened {
                    config: Box::new(config),
                    project: Box::new(project),
                },
                copy_session: route.copy_session(),
            })
        })
    })
}

pub(crate) fn project_snapshot(
    key: &str,
    config: &svode_core::space_config::SpaceConfig,
) -> SpaceInfo {
    SpaceInfo {
        id: key.to_owned(),
        name: config.name.clone(),
        icon: config.icon.clone(),
        description: config.description.clone(),
        path: key.to_owned(),
        relative_path: None,
        machine_name: None,
        machine_address: None,
        has_spaces: config
            .spaces
            .as_ref()
            .is_some_and(|spaces| !spaces.is_empty()),
        has_schema: false,
        has_app: false,
        last_opened: Some(chrono::Utc::now().to_rfc3339()),
        status: SpaceStatus::Ready,
        lfs_state: LfsState::NotApplicable,
        project_restriction: None,
        config_unreadable: None,
    }
}

#[cfg(test)]
#[test]
fn an_earlier_copy_open_cannot_replace_the_latest_window_attempt() {
    let routes = RemoteRoutes::default();
    let old = routes.begin_copy_opening("window");
    let latest = routes.begin_copy_opening("window");
    assert!(matches!(
        routes.finish_copy_opening("window", old, || panic!("old open committed")),
        Err::<(), _>(RuntimeError::RuntimeRestarted)
    ));
    assert_eq!(
        routes
            .finish_copy_opening("window", latest, || Ok(42))
            .unwrap(),
        42
    );
}
