//! Prepared local Desktop window entrypoints. All source facts come from
//! the verified server; native window identity and focus remain client-owned.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use svode_core::project::registry::LastView;
use svode_core::space_config::SpaceConfig;
use svode_runtime::RuntimeError;
use svode_runtime::channel::RequestAddress;
use svode_runtime::identity::ProjectAddress;
use svode_runtime::navigation::NavigationItem;
use svode_runtime::project_open::{
    LOCAL_LAST_VIEW_OPERATION, LOCAL_SET_LAST_VIEW_OPERATION, LocalLastView,
};
use svode_runtime::projects::{EnterProjectResult, ProjectWindowRequest, SpaceInfo};
use tauri::{AppHandle, Manager};

use super::{DegradedRecheck, LocalHostIntent, LocalHostRoute, LocalOpening, OpeningIntent};
use crate::app_windows::{self, WindowBinding, WindowView};
use crate::runtime::remote::{RemoteRoutes, channel_error, decode};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenParams {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivateParams {
    id: String,
    request: ProjectWindowRequest<NavigationItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalWindowOpening {
    #[serde(flatten)]
    result: EnterProjectResult,
    /// A valid window snapshot, but neither a project route nor a store.
    degraded_route: bool,
    /// Ownership, not a claim that the route is operational.
    host_owned: bool,
}

impl LocalWindowOpening {
    fn other_window() -> Self {
        Self {
            result: EnterProjectResult::OtherWindow,
            degraded_route: false,
            host_owned: true,
        }
    }
}

impl LocalHostRoute {
    pub(crate) fn address(&self, id: String) -> ProjectAddress {
        ProjectAddress {
            machine_id: self.channel.hello().machine.id,
            project_id: id,
        }
    }

    pub(crate) async fn last_view(&self) -> Result<LocalLastView, RuntimeError> {
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&svode_runtime::Capability::LocalProjectOpen)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        decode(
            self.channel
                .call(RequestAddress::Host, LOCAL_LAST_VIEW_OPERATION, Map::new())
                .await
                .map_err(channel_error)?,
        )
    }

    pub(in crate::runtime::remote) async fn write_last_view(
        &self,
        view: LastView,
    ) -> Result<(), RuntimeError> {
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&svode_runtime::Capability::LocalProjectOpen)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        decode(
            self.channel
                .call(
                    RequestAddress::Host,
                    LOCAL_SET_LAST_VIEW_OPERATION,
                    Map::from_iter([("view".into(), json!(view))]),
                )
                .await
                .map_err(channel_error)?,
        )
    }
}

pub(crate) async fn ensure_home(
    app: &AppHandle,
) -> Result<std::sync::Arc<LocalHostRoute>, RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    let handle = app.clone();
    routes
        .retain_local_home(
            routes.local_start_intent()?,
            &app.state::<crate::mcp::active::ActiveProjectState>(),
            move |signal| {
                handle
                    .state::<crate::runtime::RuntimeSignals>()
                    .publish(&signal);
                if matches!(
                    signal,
                    svode_runtime::signals::Signal::Project(
                        svode_runtime::signals::ProjectSignal::RegistryChanged(())
                    )
                ) {
                    app_windows::refresh_prepared_recent_projects(&handle);
                }
            },
        )
        .await
}

pub(crate) async fn local_window_snapshot(
    app: &AppHandle,
    id: String,
) -> Result<SpaceInfo, RuntimeError> {
    ensure_home(app).await?;
    verified_window_project(app, id).await
}

pub(crate) async fn verified_window_project(
    app: &AppHandle,
    id: String,
) -> Result<SpaceInfo, RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    let host = routes
        .retained_local_home()
        .await
        .ok_or(RuntimeError::RuntimeUnavailable)?;
    let info = host.registered_snapshot(&host.address(id)).await?;
    if info.status != svode_core::index::resolver::SpaceStatus::Ready {
        return Err(RuntimeError::AddressDenied);
    }
    Ok(info)
}

pub(crate) async fn remember_view(app: &AppHandle, view: LastView) -> Result<(), RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    let _serial = routes.local_view_writes.lock().await;
    // Concurrent focus changes may enqueue out of order. Never let an
    // outdated focused-view request overwrite the latest one.
    if !app
        .state::<app_windows::AppWindowState>()
        .is_remembered_view(&view)
    {
        return Ok(());
    }
    let host = routes
        .retained_local_home()
        .await
        .ok_or(RuntimeError::RuntimeUnavailable)?;
    host.write_last_view(view).await
}

pub(in crate::runtime) async fn open_request(
    app: &AppHandle,
    label: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let (id, view, request, record) = match operation {
        "open_project" => {
            let OpenParams { id } = serde_json::from_value(params).map_err(invalid_params)?;
            (id, WindowView::Project, ProjectWindowRequest::Focus, true)
        }
        "activate_home_project" => {
            let ActivateParams { id, request } =
                serde_json::from_value(params).map_err(invalid_params)?;
            (id, WindowView::Home, request, false)
        }
        _ => return Err(RuntimeError::AddressDenied),
    };
    // Home's first available project is activated automatically with Focus.
    // This passive selection can join an admitted host, never restart it.
    let explicit = record || !matches!(&request, ProjectWindowRequest::Focus);
    let result = enter(
        app,
        label,
        WindowEntry {
            id,
            view,
            request,
            record,
            recheck: None,
            explicit,
        },
    )
    .await?;
    serde_json::to_value(result).map_err(|error| RuntimeError::ResponseEncoding {
        message: error.to_string(),
    })
}

pub(in crate::runtime) async fn recheck(
    app: &AppHandle,
    label: &str,
    id: String,
    explicit: bool,
) -> Result<Value, RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    let source = routes
        .local_degraded
        .lock()
        .unwrap()
        .get(label)
        .cloned()
        .ok_or(RuntimeError::AddressDenied)?;
    if source.address.project_id != id {
        return Err(RuntimeError::AddressDenied);
    }
    let view = app
        .state::<app_windows::AppWindowState>()
        .bound_view(label, &id)
        .ok_or(RuntimeError::AddressDenied)?;
    let result = enter(
        app,
        label,
        WindowEntry {
            id,
            view,
            request: ProjectWindowRequest::Focus,
            record: false,
            recheck: Some(source.recheck()),
            explicit,
        },
    )
    .await?;
    serde_json::to_value(result).map_err(|error| RuntimeError::ResponseEncoding {
        message: error.to_string(),
    })
}

struct WindowEntry {
    id: String,
    view: WindowView,
    request: ProjectWindowRequest<NavigationItem>,
    record: bool,
    recheck: Option<DegradedRecheck>,
    explicit: bool,
}

async fn enter(
    app: &AppHandle,
    label: &str,
    entry: WindowEntry,
) -> Result<LocalWindowOpening, RuntimeError> {
    let _topology = crate::native_quit::topology_change(app)?;
    let WindowEntry {
        id,
        view,
        request,
        record,
        recheck,
        explicit,
    } = entry;
    let routes = app.state::<RemoteRoutes>();
    let attempt = routes.begin_copy_opening(label);
    if let WindowBinding::OtherWindow(owner) = app_windows::window_binding(app, label, &id) {
        if !crate::runtime::copy_address::is_remote_key(&id) {
            verified_window_project(app, id.clone()).await?;
        }
        return routes.finish_copy_opening(label, attempt, || {
            if recheck.is_some()
                || app_windows::window_binding(app, label, &id)
                    != WindowBinding::OtherWindow(owner.clone())
            {
                return Err(RuntimeError::AddressDenied);
            }
            app_windows::hand_off_to_project_window(app, &owner, &request)?;
            Ok(LocalWindowOpening::other_window())
        });
    }
    if crate::runtime::copy_address::is_remote_key(&id) {
        return routes.finish_copy_opening(label, attempt, || Err(RuntimeError::AddressDenied));
    }
    let opened = async {
        if explicit {
            ensure_home(app).await.map_err(home_failure)?;
        }
        let host = routes
            .local_host(LocalHostIntent::JoinOnly)
            .await
            .map_err(home_failure)?;
        let address = host.address(id.clone());
        if recheck
            .as_ref()
            .is_some_and(|expected| expected.address != address)
        {
            return Err(RuntimeError::AddressDenied);
        }
        if explicit && recheck.is_some() {
            host.recheck_projects().await?;
        }
        let outcome = routes
            .prepare_local_opening(
                label,
                host,
                OpeningIntent::Registered {
                    address,
                    record_open: record,
                    recheck: recheck.clone(),
                },
                routes.window(label),
            )
            .await?;
        let config = match &outcome {
            LocalOpening::Opened { route, .. } => route.config().await?,
            LocalOpening::ConfigUnreadable { project, .. } => SpaceConfig::named(&project.name),
        };
        Ok::<_, RuntimeError>((outcome, config))
    }
    .await;
    routes.finish_copy_opening(label, attempt, || {
        let (outcome, config) = opened?;
        if app.get_webview_window(label).is_none() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if recheck.is_some()
            && app_windows::window_binding(app, label, &id) != WindowBinding::Unchanged
        {
            return Err(RuntimeError::AddressDenied);
        }
        let binding = app_windows::bind_window_project(app, label, &id, view);
        if let WindowBinding::OtherWindow(owner) = binding {
            if recheck.is_some() {
                return Err(RuntimeError::AddressDenied);
            }
            app_windows::hand_off_to_project_window(app, &owner, &request)?;
            return Ok(LocalWindowOpening::other_window());
        }
        let reused = routes.publish_local_opening(label, &outcome, recheck.as_ref(), || {
            if binding == WindowBinding::Unchanged {
                app_windows::release_window_content(app, label);
            }
            app_windows::invalidate_prepared_active_context(app, label);
        })?;
        if !reused {
            super::schedule_active_context_publication(app);
        }
        let (project, degraded_route) = match outcome {
            LocalOpening::Opened { route, snapshot } => {
                if !reused {
                    route.relay(app, label);
                }
                (snapshot.expect("registered project snapshot"), false)
            }
            LocalOpening::ConfigUnreadable { project, .. } => (project, true),
        };
        if record {
            app_windows::refresh_prepared_recent_projects(app);
        }
        Ok(LocalWindowOpening {
            result: EnterProjectResult::Opened {
                config: Box::new(config),
                project,
            },
            degraded_route,
            host_owned: true,
        })
    })
}

pub(in crate::runtime) async fn retry_project(
    app: &AppHandle,
    label: &str,
    route: &std::sync::Arc<crate::runtime::remote::RemoteProject>,
) -> Result<(), RuntimeError> {
    let routes = app.state::<RemoteRoutes>();
    ensure_home(app).await?;
    if !routes.current(label, route) {
        return Err(RuntimeError::AddressDenied);
    }
    let host = routes.local_host(LocalHostIntent::JoinOnly).await?;
    host.recheck_projects().await?;
    routes.retry_prepared_route(label, route, host).await
}

impl RemoteRoutes {
    pub(in crate::runtime::remote) async fn retry_prepared_route(
        &self,
        label: &str,
        route: &std::sync::Arc<crate::runtime::remote::RemoteProject>,
        host: LocalHostRoute,
    ) -> Result<(), RuntimeError> {
        if !self.current(label, route)
            || !route.is_prepared_local()
            || !self
                .local_control
                .as_ref()
                .is_some_and(|control| std::sync::Arc::ptr_eq(control, &host.control))
        {
            return Err(RuntimeError::AddressDenied);
        }
        let outcome = host
            .select_registered(&route.address, &route.root, false)
            .await?;
        if !matches!(outcome, svode_runtime::project_open::LocalSelectionOutcome::Opened { address } if address == route.address)
            || !self.current(label, route)
        {
            return Err(RuntimeError::AddressDenied);
        }
        route.restore_selected_local_channel(host.channel).await
    }
}

/// Prepared local Home errors are a renderer-adapter envelope, not a
/// new runtime wire class. Legacy list failures keep their old behavior.
pub(in crate::runtime) fn home_failure(error: RuntimeError) -> RuntimeError {
    RuntimeError::Operation {
        code: "LOCAL_HOME_CONNECTION_UNAVAILABLE".into(),
        evidence: json!({ "failure": error }),
    }
}

fn invalid_params(error: serde_json::Error) -> RuntimeError {
    RuntimeError::InvalidParameters {
        message: error.to_string(),
    }
}
