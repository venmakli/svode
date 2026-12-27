//! Desktop's Client Only IPC adapter for the runtime registry.

use std::sync::Arc;

use svode_protocol::RuntimeError;
use svode_runtime::Request;
use svode_runtime::signals::Signal;
use svode_runtime::signals::SignalScope;
use svode_runtime::stream::Stream;
use svode_runtime::subscriptions::{SignalSubscriber, SignalSubscriptions};
use tauri::ipc::{Channel, InvokeResponseBody, JavaScriptChannelId, Response};
use tauri::{AppHandle, Manager, Webview};

use crate::error::AppError;

pub(crate) mod copy_address;
mod web_viewport;
mod window_connection;

use window_connection::DesktopRequest;
pub(crate) mod remote;

#[tauri::command]
pub(crate) async fn runtime_request(
    webview: Webview,
    request: DesktopRequest,
    channel: Option<JavaScriptChannelId>,
    connection_id: Option<u64>,
    interest_revision: Option<u64>,
    copy_session: Option<u64>,
    saved: Option<bool>,
    recipient: Option<svode_client::outcomes::Recipient>,
) -> Result<Response, RuntimeError> {
    if let Some(recipient) = recipient {
        request.admit_recipient(recipient)?;
    }
    let mut request = request;
    if let DesktopRequest::Runtime(Request::Call { operation, params })
    | DesktopRequest::LinkedSession(remote::linked_sessions::LinkedSessionRequest::Call {
        operation,
        params,
        ..
    }) = &mut request
    {
        svode_client::terminal::decode_position(operation, params)?;
    }
    let app = webview.app_handle();
    let label = webview.label();
    let window = webview.window();
    let window_label = window.label();
    // Fence source admission before any async host lookup or dispatch.
    let source_epoch = app
        .state::<svode_runtime::content_source::ContentSourceState>()
        .epoch(label);
    let (request, credential_request) = match request {
        DesktopRequest::Runtime(request) => (request, false),
        DesktopRequest::GitCredentials(request) => {
            let (operation, params) = request.into_call();
            (
                Request::Call {
                    operation: operation.into(),
                    params: serde_json::Value::Object(params),
                },
                true,
            )
        }
        DesktopRequest::LinkedSession(request) => {
            let stream = channel.map(|id| {
                let channel: Channel<InvokeResponseBody> = id.channel_on(webview.clone());
                Stream::new(move |json| channel.send(InvokeResponseBody::Json(json)).is_ok())
            });
            let result = Box::pin(request.handle(app, window_label, source_epoch, stream)).await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
        DesktopRequest::SessionContent(request) => {
            let result =
                Box::pin(request.handle(app, label, window_label, copy_session, source_epoch))
                    .await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
        DesktopRequest::Import(request) => {
            let result =
                Box::pin(request.handle(app, label, window_label, copy_session, source_epoch))
                    .await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
        DesktopRequest::ChatAttachments(request) => {
            let stream = channel.map(|id| {
                let channel: Channel<InvokeResponseBody> = id.channel_on(webview.clone());
                Stream::new(move |json| channel.send(InvokeResponseBody::Json(json)).is_ok())
            });
            let result = Box::pin(request.handle(
                app,
                label,
                window_label,
                copy_session,
                source_epoch,
                stream,
            ))
            .await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
        DesktopRequest::Viewport(request) => {
            let result =
                Box::pin(request.handle(app, label, window_label, copy_session, source_epoch))
                    .await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
        DesktopRequest::Window(request) => {
            let result = request.handle(app, window_label, copy_session).await?;
            return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
        }
    };
    // A queued call can arrive after its external project was retired.
    // Checking only a matched remote route would let a host-scoped operation
    // fall through to this device when that route is no longer present.
    if let Some(session) = copy_session {
        app.state::<remote::RemoteRoutes>()
            .admit_copy_session(window_label, session)?;
    }
    let signals = app.state::<RuntimeSignals>();
    // Tauri dispatches commands concurrently. Keep the per-WebView
    // admission guard through application so a late release cannot undo
    // a newer declaration. Ordinary reads never acquire this guard.
    let key = match &request {
        Request::SetSignalInterest { scope, .. } => Some(Registration::Scope(scope.clone())),
        Request::Call { operation, params }
            if matches!(operation.as_str(), "watch_space" | "unwatch_space") =>
        {
            Some(Registration::Tree(
                params["space"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned(),
            ))
        }
        _ => None,
    };
    let renderer;
    let mut revisions;
    if let Some(key) = key {
        let id = connection_id.ok_or(RuntimeError::RuntimeRestarted)?;
        renderer = signals.renderer(label, id)?;
        revisions = renderer.revisions.lock().await;
        // A replacement may have completed while waiting on the old command.
        if signals.subscriber(label, id).is_none() {
            return Err(RuntimeError::RuntimeRestarted);
        }
        if !revisions.admit(
            (id, copy_session, key),
            interest_revision.ok_or(RuntimeError::AddressDenied)?,
        ) {
            return Ok(Response::new(InvokeResponseBody::Json("null".into())));
        }
    }
    let body = match request {
        Request::Call {
            operation,
            mut params,
        } => {
            let saved = svode_client::targets::saved_metadata(
                &operation,
                copy_session,
                saved.unwrap_or(false),
            )?;
            // Native OS handoff consumes the proof inside Desktop. It is
            // not a generic renderer path lookup operation.
            if matches!(
                operation.as_str(),
                "content_source_native_path"
                    | svode_protocol::routing::names::LOCAL_NATIVE_PROJECT_PATH
                    | svode_protocol::routing::names::LOCAL_CONFIG_REPAIR_READ
                    | svode_protocol::routing::names::LOCAL_CONFIG_REPAIR_RESOLVE
            ) {
                return Err(RuntimeError::AddressDenied);
            }
            let _topology = if operation == "delete_project" {
                Some(crate::native_quit::topology_change(app)?)
            } else {
                None
            };
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if operation == "list_projects" {
                if !params.as_object().is_some_and(|object| object.is_empty()) {
                    return Err(RuntimeError::InvalidParameters {
                        message: "list_projects takes no parameters".into(),
                    });
                }
                let projects = app
                    .state::<remote::RemoteRoutes>()
                    .refresh_local_catalogue()
                    .await
                    .map_err(remote::local::windows::home_failure)?;
                let handle = app.clone();
                let projects = crate::commands::blocking(move || {
                    Ok(handle
                        .state::<crate::ssh::catalog::MachineCatalog>()
                        .with_saved_projects(projects))
                })
                .await?;
                return Ok(Response::new(InvokeResponseBody::Json(
                    serde_json::to_string(&projects).map_err(|error| {
                        RuntimeError::ResponseEncoding {
                            message: error.to_string(),
                        }
                    })?,
                )));
            }
            // Only the typed device request may stage native bytes and
            // admit a keyed import. The R2 prepare/publish/cancel vocabulary
            // is internal to that adapter, not a second renderer wire.
            if (!credential_request && operation.starts_with("git_credential_"))
                || operation == "git_save_http_credentials"
            {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            if operation.starts_with("attachments_import_")
                || operation.starts_with("session_attachments_")
                || matches!(
                    operation.as_str(),
                    "content_source_web_issue"
                        | "content_source_web_resource"
                        | "content_source_session_issue"
                        | "content_source_session_web_issue"
                        | "content_source_session_web_raw"
                        | "content_source_session_html_preview"
                )
            {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            let full_session_catalog = operation == "agent_sessions_list"
                || (operation == "agent_sessions_refresh"
                    && params
                        .get("routineTarget")
                        .is_none_or(serde_json::Value::is_null));
            let terminal_attempt = if full_session_catalog {
                svode_client::terminal::Attempt::take(&mut params)?
            } else {
                None
            };
            if operation == "open_project"
                && let Some(key) = params.get("id").and_then(serde_json::Value::as_str)
                && copy_address::is_remote_key(key)
            {
                let opened = remote::copy::open_copy(app, window_label, key).await?;
                let json = serde_json::to_string(&opened).map_err(|error| {
                    RuntimeError::ResponseEncoding {
                        message: error.to_string(),
                    }
                })?;
                return Ok(Response::new(InvokeResponseBody::Json(json)));
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            {
                if matches!(operation.as_str(), "open_project" | "activate_home_project") {
                    if copy_session.is_some() {
                        return Err(RuntimeError::AddressDenied);
                    }
                    let result =
                        remote::local::windows::open_request(app, window_label, &operation, params)
                            .await?;
                    return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
                }
                if copy_session.is_none()
                    && matches!(
                        operation.as_str(),
                        "open_project_folder" | "create_project" | "project_clone"
                    )
                {
                    remote::local::windows::ensure_home(app).await?;
                }
            }
            if matches!(operation.as_str(), "open_project" | "activate_home_project") {
                app.state::<remote::RemoteRoutes>()
                    .cancel_copy_opening(window_label);
            }
            let delivery =
                channel.map(|id| -> Channel<InvokeResponseBody> { id.channel_on(webview.clone()) });
            let stream = delivery.clone().map(|channel| {
                Stream::new(move |json| channel.send(InvokeResponseBody::Json(json)).is_ok())
            });
            // The prepared local host provisioning workflow keeps the
            // admitted Home connection across clone and typed root-clone
            // credential requests. No project-window route or embedded
            // fallback can substitute that connection.
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(result) = app
                .state::<remote::RemoteRoutes>()
                .try_local_home_provisioning(&operation, &params, stream.as_ref(), copy_session)
                .await?
            {
                return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(result) = app
                .state::<remote::RemoteRoutes>()
                .try_host_settings(
                    window_label,
                    &operation,
                    &params,
                    copy_session,
                    app.package_info(),
                )
                .await?
            {
                return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
            }
            // Resolve the target before asynchronous navigation admission.
            let routes = app.state::<remote::RemoteRoutes>();
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let saved_search =
                routes.saved_local_search_path(window_label, &operation, &params, copy_session)?;
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            let saved_search: Option<String> = None;
            let saved_path = if saved {
                Some(
                    params
                        .get("projectPath")
                        .and_then(serde_json::Value::as_str)
                        .ok_or(RuntimeError::AddressDenied)?,
                )
            } else {
                saved_search.as_deref()
            };
            let active = if saved_path.is_none() {
                let route = routes
                    .route_call(window_label, &operation, &params)?
                    .ok_or(RuntimeError::AddressDenied)?;
                if copy_session != route.copy_session() {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                Some(route)
            } else {
                None
            };
            let navigation = if svode_client::navigation::carries_keys(&operation) {
                remote::linked_sessions::validate_navigation(app, window_label, &operation, &params)
                    .await?
            } else {
                None
            };
            if let Some(path) = saved_path {
                let external = copy_address::is_remote_key(path);
                let route = if external {
                    remote::linked_sessions::saved_remote_route(app, path).await?
                } else {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if saved_search.is_some() {
                        routes.saved_local_search_route(path).await?
                    } else {
                        remote::linked_sessions::saved_local_route(app, path).await?
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                    return Err(RuntimeError::AddressDenied);
                };
                if app
                    .state::<svode_runtime::content_source::ContentSourceState>()
                    .epoch(window_label)
                    != source_epoch
                {
                    route.close();
                    return Err(RuntimeError::RuntimeRestarted);
                }
                let result = match &navigation {
                    Some(admission) => route.call_navigation(&operation, params, admission).await,
                    None => route.call(&operation, params, None).await,
                };
                let result = if external {
                    route
                        .describe_action_error(result, app.package_info())
                        .await
                } else {
                    result
                };
                route.close();
                if app
                    .state::<svode_runtime::content_source::ContentSourceState>()
                    .epoch(window_label)
                    != source_epoch
                {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                let result = result?;
                let result = if operation == "agent_sessions_list_saved" {
                    svode_client::agent_sessions::linked::read_only_session_snapshot(result)
                } else {
                    result
                };
                return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
            }
            let remote = active.ok_or(RuntimeError::AddressDenied)?;
            let snapshot_proof = if full_session_catalog {
                remote::linked_sessions::admit_active_snapshot(
                    app,
                    window_label,
                    &params,
                    source_epoch,
                )
                .await
            } else {
                None
            };
            if !routes.current(window_label, &remote) {
                return Err(RuntimeError::RuntimeRestarted);
            }
            if matches!(operation.as_str(), "watch_space" | "unwatch_space")
                && connection_id
                    .and_then(|id| signals.subscriber(label, id))
                    .is_none()
            {
                return Err(AppError::General("Runtime signal channel is closed".into()).into());
            }
            let content = matches!(
                operation.as_str(),
                "content_source_issue" | "content_source_validate"
            );
            if content
                && app
                    .state::<svode_runtime::content_source::ContentSourceState>()
                    .epoch(label)
                    != source_epoch
            {
                return Err(RuntimeError::AddressDenied);
            }
            let stream = delivery.map(|channel| {
                let app = app.clone();
                let label = window_label.to_owned();
                let current = remote.clone();
                Stream::new(move |json| {
                    // The delivery destination is a window, not an
                    // everlasting copy identity. Fence frames even when
                    // a local route has no opaque SSH copySession.
                    app.state::<remote::RemoteRoutes>()
                        .with_current(&label, &current, || {
                            channel.send(InvokeResponseBody::Json(json)).is_ok()
                        })
                        .unwrap_or(false)
                })
            });
            let result = match &navigation {
                Some(admission) => remote.call_navigation(&operation, params, admission).await,
                None => remote.call(&operation, params, stream).await,
            };
            let result = remote
                .describe_action_error(result, app.package_info())
                .await;
            if content
                && app
                    .state::<svode_runtime::content_source::ContentSourceState>()
                    .epoch(label)
                    != source_epoch
            {
                if operation == "content_source_issue"
                    && let Ok(value) = &result
                    && let Some(token) = value["capabilityToken"].as_str()
                {
                    remote.release_content_token(token);
                }
                return Err(RuntimeError::AddressDenied);
            }
            if !svode_client::outcomes::original_handle(&operation)
                && !app
                    .state::<remote::RemoteRoutes>()
                    .current(window_label, &remote)
            {
                return Err(RuntimeError::RuntimeRestarted);
            }
            let mut value = result?;
            if full_session_catalog {
                if let Some(fields) = value.as_object_mut() {
                    fields.remove("terminalResolution");
                }
                remote::linked_sessions::capture_active_snapshot(
                    app,
                    window_label,
                    snapshot_proof.as_ref(),
                    &value,
                )
                .await;
                if !routes.current(window_label, &remote) {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                svode_client::terminal::Attempt::reconcile(terminal_attempt, &mut value);
            }
            value.to_string()
        }
        Request::SetSignalInterest { scope, enabled } => {
            let subscriber = connection_id
                .and_then(|id| signals.subscriber(label, id))
                .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?;
            // Own-installation execution-host invalidations are relayed
            // by the retained host. An external execution-host subscription
            // must carry its exact copy session and use that project's route.
            if copy_session.is_none()
                && matches!(&scope, svode_runtime::signals::SignalScope::ExecutionHost)
            {
                subscriber.set_signal_interest(scope.clone(), enabled)?;
                return Ok(Response::new(InvokeResponseBody::Json("null".into())));
            }
            if let Some(remote) = app
                .state::<remote::RemoteRoutes>()
                .window(window_label)
                .filter(|remote| remote.matches_scope(&scope))
            {
                if copy_session.is_some() && copy_session != remote.copy_session() {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                remote.set_interest(scope, enabled).await?;
                return Ok(Response::new(InvokeResponseBody::Json("null".into())));
            }
            if copy_session.is_some() {
                return Err(RuntimeError::RuntimeRestarted);
            }
            // Home invalidations come from the retained host relay.
            if matches!(&scope, svode_runtime::signals::SignalScope::Host) {
                subscriber.set_signal_interest(scope, enabled)?;
                return Ok(Response::new(InvokeResponseBody::Json("null".into())));
            }
            return Err(RuntimeError::AddressDenied);
        }
        Request::ConnectSignals => {
            let channel = channel.ok_or_else(|| RuntimeError::InvalidParameters {
                message: "A runtime signal channel is required".into(),
            })?;
            signals
                .connect(label, channel.channel_on(webview.clone()))
                .to_string()
        }
    };
    Ok(Response::new(InvokeResponseBody::Json(body)))
}

fn remote_call_route(
    app: &AppHandle,
    window: &str,
    operation: &str,
    params: &serde_json::Value,
) -> Result<Option<Arc<remote::RemoteProject>>, RuntimeError> {
    app.state::<remote::RemoteRoutes>()
        .route_call(window, operation, params)
}

#[derive(Eq, PartialEq, Hash)]
enum Registration {
    Scope(SignalScope),
    Tree(String),
}

type RendererRevisions = svode_client::interests::Revisions<(u64, Option<u64>, Registration)>;

struct Renderer {
    id: u64,
    channel: Channel<InvokeResponseBody>,
    revisions: Arc<tokio::sync::Mutex<RendererRevisions>>,
}

#[derive(Default)]
pub(crate) struct RuntimeSignals {
    subscriptions: Arc<SignalSubscriptions>,
    channels: std::sync::Mutex<std::collections::HashMap<String, Arc<Renderer>>>,
}

impl RuntimeSignals {
    fn connect(&self, label: &str, channel: Channel<InvokeResponseBody>) -> u64 {
        let mut channels = self.channels.lock().unwrap();
        let destination = channel.clone();
        let executor = tauri::async_runtime::handle();
        let (id, _) = self
            .subscriptions
            .connect(executor.inner(), label, move |signal| {
                if let Ok(body) = serde_json::to_string(signal)
                    && let Err(error) = channel.send(InvokeResponseBody::Json(body))
                {
                    tracing::debug!("runtime signal receiver is unavailable: {error}");
                }
            });
        // A command already applying to the project finishes before
        // declarations from the replacement WebView. IDs isolate revisions.
        let revisions = channels
            .get(label)
            .map(|prior| prior.revisions.clone())
            .unwrap_or_default();
        channels.insert(
            label.to_owned(),
            Arc::new(Renderer {
                id,
                channel: destination,
                revisions,
            }),
        );
        id
    }

    fn renderer(&self, label: &str, id: u64) -> Result<Arc<Renderer>, RuntimeError> {
        self.channels
            .lock()
            .unwrap()
            .get(label)
            .filter(|renderer| renderer.id == id)
            .cloned()
            .ok_or(RuntimeError::RuntimeRestarted)
    }

    fn subscriber(&self, label: &str, id: u64) -> Option<Arc<SignalSubscriber>> {
        self.subscriptions.subscriber(label, id)
    }

    fn deliver_remote(&self, label: &str, signal: serde_json::Value) {
        let renderer = self.channels.lock().unwrap().get(label).cloned();
        if let Some(renderer) = renderer {
            let _ = renderer
                .channel
                .send(InvokeResponseBody::Json(signal.to_string()));
        }
    }

    pub(crate) fn release(&self, label: &str) {
        self.channels.lock().unwrap().remove(label);
        let executor = tauri::async_runtime::handle();
        self.subscriptions.disconnect(executor.inner(), label);
    }

    #[cfg(test)]
    pub(crate) fn subscribe_for_test(
        &self,
        label: &str,
        scope: SignalScope,
        callback: impl Fn(InvokeResponseBody) -> tauri::Result<()> + Send + Sync + 'static,
    ) {
        let id = self.connect(label, Channel::new(callback));
        self.subscriber(label, id)
            .expect("runtime subscriber")
            .set_signal_interest(scope, true)
            .expect("runtime signal interest");
    }

    pub(crate) fn publish(&self, signal: &Signal) {
        self.subscriptions.publish(signal);
    }

    /// Reuse the exact renderer-interest owner for Home relays,
    /// without retaining an AppHandle (and thus the route owner itself).
    #[cfg(test)]
    pub(crate) fn home_catalogue_delivery(&self) -> impl Fn(Signal) + Send + Sync + 'static {
        let subscriptions = self.subscriptions.clone();
        move |signal| subscriptions.publish(&signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_for_a_replaced_connection_do_not_get_the_new_subscriber() {
        let signals = RuntimeSignals::default();
        let old_id = signals.connect("main", Channel::new(|_| Ok(())));
        let id = signals.connect("main", Channel::new(|_| Ok(())));

        assert!(signals.renderer("main", old_id).is_err());
        assert!(signals.renderer("main", id).is_ok());
        assert!(signals.subscriber("main", old_id).is_none());
        assert!(signals.subscriber("other", id).is_none());
        assert_eq!(signals.subscriber("main", id).unwrap().id(), id);
    }

    #[test]
    fn navigation_and_mcp_changes_use_project_and_host_interest() {
        let signals = RuntimeSignals::default();
        let (delivered, received) = std::sync::mpsc::channel();
        for (label, scope) in [
            ("settings", SignalScope::Host),
            (
                "home",
                SignalScope::Project {
                    project: "/selected".into(),
                },
            ),
            (
                "other",
                SignalScope::Project {
                    project: "/other".into(),
                },
            ),
        ] {
            let delivered = delivered.clone();
            signals.subscribe_for_test(label, scope, move |signal| {
                delivered
                    .send((label, signal.deserialize::<serde_json::Value>().unwrap()))
                    .unwrap();
                Ok(())
            });
        }

        signals.publish(&Signal::navigation_changed("/selected".into()));
        signals.publish(&Signal::mcp_status_changed());

        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [
                (
                    "home",
                    serde_json::json!({
                        "name": "navigation:changed",
                        "payload": { "projectPath": "/selected" }
                    })
                ),
                (
                    "settings",
                    serde_json::json!({ "name": "mcp:status-changed", "payload": null })
                )
            ]
        );
    }

    #[test]
    fn project_lifecycle_signals_follow_the_host_and_project_interests() {
        use svode_runtime::signals::ProjectSignal;

        let signals = RuntimeSignals::default();
        let (delivered, received) = std::sync::mpsc::channel();
        for (label, scope) in [
            ("host", SignalScope::Host),
            (
                "project",
                SignalScope::Project {
                    project: "/project".into(),
                },
            ),
            (
                "other",
                SignalScope::Project {
                    project: "/other".into(),
                },
            ),
            (
                "space",
                SignalScope::Space {
                    project: "/project".into(),
                    space: "/project/notes".into(),
                },
            ),
        ] {
            let delivered = delivered.clone();
            signals.subscribe_for_test(label, scope, move |signal| {
                delivered
                    .send((label, signal.deserialize::<serde_json::Value>().unwrap()))
                    .unwrap();
                Ok(())
            });
        }

        signals.publish(&Signal::Project(ProjectSignal::RegistryChanged(())));
        signals.publish(&Signal::Project(ProjectSignal::SpaceRemoved {
            project_path: "/project".into(),
            space_id: "notes".into(),
        }));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [
                (
                    "host",
                    serde_json::json!({"name": "projects:changed", "payload": null})
                ),
                (
                    "project",
                    serde_json::json!({
                        "name": "space:removed",
                        "payload": {"projectPath": "/project", "spaceId": "notes"}
                    })
                ),
            ]
        );
    }

    #[test]
    fn storage_and_variable_signals_preserve_evidence_and_follow_scope() {
        use svode_core::storage::{lfs::LfsState, lfs_download::LfsStatus};
        use svode_core::variables::{Change, Revision};
        use svode_runtime::signals::{
            AssetsChange, LfsStateChange, StorageSignal, VariablesChange,
        };

        let signals = RuntimeSignals::default();
        let (delivered, received) = std::sync::mpsc::channel();
        for (label, scope) in [
            ("host", SignalScope::Host),
            (
                "project",
                SignalScope::Project {
                    project: "/project".into(),
                },
            ),
            (
                "other",
                SignalScope::Project {
                    project: "/other".into(),
                },
            ),
            (
                "assets",
                SignalScope::Space {
                    project: "/project".into(),
                    space: "/project/media".into(),
                },
            ),
            (
                "notes",
                SignalScope::Space {
                    project: "/project".into(),
                    space: "/project/notes".into(),
                },
            ),
        ] {
            let delivered = delivered.clone();
            signals.subscribe_for_test(label, scope, move |signal| {
                delivered
                    .send((label, signal.deserialize::<serde_json::Value>().unwrap()))
                    .unwrap();
                Ok(())
            });
        }

        signals.publish(&Signal::variables(VariablesChange::Mutation(Change {
            owner_path: "/project/.svode".into(),
            names: vec!["TOKEN".into()],
            revision: Revision("revision".into()),
            portable_changed: true,
            portable_digest: Some("private".into()),
        })));
        signals.publish(&Signal::variables(VariablesChange::Owner {
            owner_path: "/project/.svode".into(),
        }));
        signals.publish(&Signal::variables(VariablesChange::Unspecified(())));
        signals.publish(&Signal::Storage(StorageSignal::LfsStateChanged(
            LfsStateChange {
                project_path: "/project".into(),
                space_id: Some("media".into()),
                status: LfsStatus {
                    state: LfsState::Pulling,
                    ..Default::default()
                },
            },
        )));
        signals.publish(&Signal::Storage(StorageSignal::AssetsChanged(
            AssetsChange {
                project_path: "/project".into(),
                space: "/project/media".into(),
            },
        )));

        let changes: Vec<_> = received.try_iter().collect();
        assert_eq!(
            changes[..4],
            [
                (
                    "host",
                    serde_json::json!({
                        "name": "app-settings:variables-changed",
                        "payload": {"ownerPath": "/project/.svode", "names": ["TOKEN"], "revision": "revision", "portableChanged": true}
                    })
                ),
                (
                    "host",
                    serde_json::json!({"name": "app-settings:variables-changed", "payload": {"ownerPath": "/project/.svode"}})
                ),
                (
                    "host",
                    serde_json::json!({"name": "app-settings:variables-changed", "payload": null})
                ),
                (
                    "project",
                    serde_json::json!({
                        "name": "space:lfs_state_changed",
                        "payload": {"projectPath": "/project", "spaceId": "media", "state": "pulling", "missing": null, "unsent": null}
                    })
                ),
            ]
        );
        let mut assets = changes[4..].to_vec();
        assets.sort_by_key(|(label, _)| *label);
        assert_eq!(
            assets,
            ["assets", "project"].map(|label| (
                label,
                serde_json::json!({
                    "name": "space:assets_changed",
                    "payload": {"projectPath": "/project", "space": "/project/media"}
                })
            ))
        );
    }

    #[test]
    fn routine_signals_follow_project_and_space_interests() {
        use svode_core::routines::model::{RoutineInvalidationPayload, RoutineOwnerKind};

        let signals = RuntimeSignals::default();
        let (delivered, received) = std::sync::mpsc::channel();
        let project_delivered = delivered.clone();
        signals.subscribe_for_test(
            "project",
            SignalScope::Project {
                project: "/project".into(),
            },
            move |_| {
                project_delivered.send("project").unwrap();
                Ok(())
            },
        );
        signals.subscribe_for_test(
            "space",
            SignalScope::Space {
                project: "/project".into(),
                space: "/project/space".into(),
            },
            move |_| {
                delivered.send("space").unwrap();
                Ok(())
            },
        );
        let announce = |project: &str, space: &str| {
            signals.publish(&Signal::routine(RoutineInvalidationPayload {
                project_path: project.into(),
                space_path: space.into(),
                owner_kind: RoutineOwnerKind::Collection,
                owner_path: "Tasks".into(),
            }));
            let mut windows = received.try_iter().collect::<Vec<_>>();
            windows.sort_unstable();
            windows
        };

        assert!(announce("/other", "/project/space").is_empty());
        assert_eq!(announce("/project", "/project/other"), ["project"]);
        assert_eq!(announce("/project", "/project/space"), ["project", "space"]);

        let space_id = 1;
        let space_subscriber = signals.subscriber("space", space_id).unwrap();
        space_subscriber
            .set_signal_interest(
                SignalScope::Space {
                    project: "/project".into(),
                    space: "/project/space".into(),
                },
                false,
            )
            .unwrap();
        assert_eq!(announce("/project", "/project/space"), ["project"]);

        // A replacement channel starts with an empty set and old requests
        // cannot set interest on the replacement.
        signals.connect("space", Channel::new(|_| Ok(())));
        assert!(signals.subscriber("space", space_id).is_none());
        assert_eq!(announce("/project", "/project/space"), ["project"]);
    }

    #[test]
    fn agent_and_actor_signals_reach_their_interested_windows() {
        use serde_json::json;
        use svode_core::actors::resolver::ActorInvalidationPayload;
        use svode_runtime::signals::{ActorSignal, AgentContextInvalidation, DeviceAgentSignal};

        let signals = RuntimeSignals::default();
        let (delivered, received) = std::sync::mpsc::channel();
        for (label, scope) in [
            ("settings", SignalScope::Host),
            (
                "actors",
                SignalScope::Project {
                    project: "/project".into(),
                },
            ),
            (
                "context",
                SignalScope::Space {
                    project: "/project".into(),
                    space: "/project/notes".into(),
                },
            ),
            (
                "unrelated",
                SignalScope::Space {
                    project: "/other".into(),
                    space: "/other/notes".into(),
                },
            ),
        ] {
            let delivered = delivered.clone();
            signals.subscribe_for_test(label, scope, move |signal| {
                delivered
                    .send((label, signal.deserialize::<serde_json::Value>().unwrap()))
                    .unwrap();
                Ok(())
            });
        }
        let announce = |signal| {
            signals.publish(&signal);
            let mut windows = received.try_iter().collect::<Vec<_>>();
            windows.sort_unstable_by_key(|(label, _)| *label);
            windows
        };
        for (signal, name) in [
            (
                DeviceAgentSignal::CustomChanged(()),
                "agents:custom-changed",
            ),
            (
                DeviceAgentSignal::EnabledChanged(()),
                "agents:enabled-changed",
            ),
        ] {
            assert_eq!(
                announce(Signal::DeviceAgents(signal)),
                [("settings", json!({"name": name, "payload": null}))]
            );
        }
        assert_eq!(
            announce(Signal::Actors(ActorSignal::CatalogInvalidated {
                project_path: "/project".into(),
                evidence: ActorInvalidationPayload {
                    repository_id: "/project/repo".into(),
                    generation: Some(4),
                },
            })),
            [(
                "actors",
                json!({
                    "name": "actors:invalidated",
                    "payload": {"projectPath": "/project", "repositoryId": "/project/repo", "generation": 4},
                })
            )]
        );
        assert_eq!(
            announce(Signal::Actors(ActorSignal::AgentActorsInvalidated {
                project_path: "/project".into(),
                owner_path: "/project".into(),
            })),
            [(
                "actors",
                json!({
                    "name": "agent-actors:invalidated",
                    "payload": {"projectPath": "/project", "ownerPath": "/project"}
                })
            )]
        );
        let context = json!({
            "name": "agent-context:changed",
            "payload": {"projectPath": "/project", "spacePath": "/project/notes", "paths": ["AGENTS.md"]}
        });
        assert_eq!(
            announce(Signal::agent_context(AgentContextInvalidation {
                project_path: "/project".into(),
                space_path: "/project/notes".into(),
                paths: vec!["AGENTS.md".into()],
            })),
            [("actors", context.clone()), ("context", context)]
        );
    }
}
