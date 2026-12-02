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

use super::{RemoteProject, RemoteRoutes};

pub(crate) type CopyConnector = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<ChannelClient, ChannelError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(super) struct CopySource {
    pub(super) address: ProjectAddress,
    pub(super) connect: CopyConnector,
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
    fn begin_copy_opening(&self, label: &str) -> u64 {
        let attempt = NEXT_COPY_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        self.copy_attempts
            .lock()
            .unwrap()
            .insert(label.to_owned(), attempt);
        attempt
    }

    fn finish_copy_opening<T>(
        &self,
        label: &str,
        attempt: u64,
        finish: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut attempts = self.copy_attempts.lock().unwrap();
        if attempts.get(label) != Some(&attempt) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        attempts.remove(label);
        finish()
    }

    pub(in crate::runtime) fn cancel_copy_opening(&self, label: &str) {
        self.copy_attempts.lock().unwrap().remove(label);
    }

    /// Registers a transport obtained by opening a copy on an authenticated host.
    pub(crate) fn prepare_copy(&self, address: ProjectAddress, connect: CopyConnector) -> String {
        let key = project_key(&address);
        self.copies
            .lock()
            .unwrap()
            .insert(key.clone(), CopySource { address, connect });
        key
    }

    /// A live authenticated channel is handed over once. The dialog keeps a
    /// lease on an unconsumed channel and releases it on cancel or timeout.
    /// 3.4e supplies the persistent reconnect strategy.
    pub(crate) fn prepare_authenticated_copy(
        &self,
        address: ProjectAddress,
        channel: ChannelClient,
    ) -> (String, PreparedCopy) {
        let ready = Arc::new(PreparedState {
            channel: std::sync::Mutex::new(Some(channel)),
            taken: tokio::sync::Notify::new(),
        });
        let source = ready.clone();
        let key = self.prepare_copy(
            address,
            Arc::new(move || {
                let result = source
                    .channel
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or(ChannelError::Closed);
                source.taken.notify_one();
                Box::pin(std::future::ready(result))
            }),
        );
        (key, PreparedCopy(ready))
    }

    pub(super) fn project_copy(&self, key: &str) -> Result<Arc<RemoteProject>, RuntimeError> {
        self.copies
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(|source| Arc::new(RemoteProject::external(source)))
            .ok_or(RuntimeError::AddressDenied)
    }
}

struct PreparedState {
    channel: std::sync::Mutex<Option<ChannelClient>>,
    taken: tokio::sync::Notify,
}

pub(crate) struct PreparedCopy(Arc<PreparedState>);

impl PreparedCopy {
    pub(crate) async fn taken(&self) {
        self.0.taken.notified().await;
    }
}

impl Drop for PreparedCopy {
    fn drop(&mut self) {
        self.0.channel.lock().unwrap().take();
    }
}

pub(in crate::runtime) async fn open_copy(
    app: &AppHandle,
    label: &str,
    key: &str,
) -> Result<CopyOpenResult, RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    let mut route = routes.project_copy(key)?;
    let attempt = routes.begin_copy_opening(label);
    match app_windows::window_binding(app, label, key) {
        WindowBinding::OtherWindow(owner) => {
            return routes.finish_copy_opening(label, attempt, || {
                app_windows::hand_off_to_project_window(app, &owner, &ProjectWindowRequest::Focus)?;
                Ok(CopyOpenResult::other_window())
            });
        }
        WindowBinding::Unchanged => {
            if let Some(active) = routes
                .window(label)
                .filter(|active| active.root_key() == key)
            {
                route = active;
            }
        }
        WindowBinding::Bound { .. } => {}
    }

    // The handshake and all initial reads go to the selected host first.
    let config = route.config().await;
    routes.finish_copy_opening(label, attempt, || {
        let config = config?;
        let project = project_snapshot(key, &config);
        if app.get_webview_window(label).is_none() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        match app_windows::bind_window_project(app, label, key, WindowView::Project) {
            WindowBinding::OtherWindow(owner) => {
                app_windows::hand_off_to_project_window(app, &owner, &ProjectWindowRequest::Focus)?;
                return Ok(CopyOpenResult::other_window());
            }
            WindowBinding::Bound { .. } | WindowBinding::Unchanged => {}
        }
        if !routes.current(label, &route) {
            app.state::<crate::mcp::active::ActiveProjectState>()
                .clear_window(label);
            routes.bind(label, route.clone());
            route.relay(app, label);
        }

        Ok(CopyOpenResult {
            result: EnterProjectResult::Opened {
                config: Box::new(config),
                project,
            },
            copy_session: route.copy_session(),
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
        has_spaces: config
            .spaces
            .as_ref()
            .is_some_and(|spaces| !spaces.is_empty()),
        has_schema: false,
        has_app: false,
        last_opened: Some(chrono::Utc::now().to_rfc3339()),
        status: SpaceStatus::Ready,
        lfs_state: LfsState::NotApplicable,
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
