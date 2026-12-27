//! Same-device App presentation, with an issued viewer lease rather than a
//! connection-owned process. No endpoint forwarding or new listener.
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_protocol::{Capability, RuntimeError};
use svode_runtime::{
    apps::control::ProcessControlAction,
    channel::{ChannelClient, ChannelError},
    content_source::{
        ContentSourceState,
        native::{NativePathProof, NativeSource},
        web::{Theme, WebSourceDescriptor},
    },
};
use tauri::{AppHandle, Manager};
use tauri_plugin_opener::OpenerExt;

use super::{RemoteProject, RemoteRoutes, channel_error};
use crate::apps::{AppSourceState, SourceOwner};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocalAppTarget {
    pub project_path: String,
    pub space_id: Option<String>,
    pub owner_path: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppViewRefresh {
    Status,
    Reconcile,
    RetryOpening,
}

#[derive(Debug, Clone, Copy)]
enum Intent {
    Open,
    Refresh(AppViewRefresh),
    Control(ProcessControlAction),
}

/// An exact local channel and App address; the lifetime is the viewer's,
/// not the lifetime of the running App. New channels need new openings.
pub(super) struct LocalAppConnection {
    route: Arc<RemoteProject>,
    client: Arc<ChannelClient>,
    target: LocalAppTarget,
}

impl LocalAppConnection {
    pub(super) async fn admit(
        route: Arc<RemoteProject>,
        target: LocalAppTarget,
    ) -> Result<Self, RuntimeError> {
        if !route.is_prepared_local() || route.root_key() != target.project_path {
            return Err(RuntimeError::AddressDenied);
        }
        let client = route.connect().await?;
        if !client
            .hello()
            .capabilities
            .contains(&Capability::AppProcess)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let connection = Self {
            route,
            client,
            target,
        };
        connection.current().await?;
        Ok(connection)
    }

    async fn current(&self) -> Result<(), RuntimeError> {
        if self.client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.route
            .require_client(&*self.route.state.lock().await, &self.client)
    }

    /// Use only the admitted channel. The existing Host operation keys a
    /// mutation once; a lost result is not a retry or a newly issued URL.
    async fn inspect(&self, intent: Intent) -> Result<Value, RuntimeError> {
        self.current().await?;
        let mut params = Map::from_iter([
            ("spaceId".into(), json!(self.target.space_id)),
            ("ownerPath".into(), json!(self.target.owner_path)),
        ]);
        let (operation, mutation) = match intent {
            Intent::Open
            | Intent::Refresh(AppViewRefresh::RetryOpening | AppViewRefresh::Reconcile) => {
                params.insert(
                    "opening".into(),
                    json!(!matches!(
                        intent,
                        Intent::Refresh(AppViewRefresh::Reconcile)
                    )),
                );
                ("app_local_view_prepare", true)
            }
            Intent::Refresh(AppViewRefresh::Status) => ("app_local_view_status", false),
            Intent::Control(action) => {
                params.insert("action".into(), json!(action));
                ("app_local_view_control", true)
            }
        };
        let reply = if mutation {
            self.client
                .call_keyed(
                    self.route.project_target(),
                    operation,
                    params,
                    self.client.operation_key(),
                )
                .await
        } else {
            self.client
                .call(self.route.project_target(), operation, params)
                .await
        }
        .map_err(|error| {
            if mutation && !matches!(error, ChannelError::Operation(_)) {
                RuntimeError::OperationOutcomeUnknown
            } else {
                channel_error(error)
            }
        })?;
        self.current().await?;
        self.directory(&reply)?;
        Ok(reply)
    }

    /// The original physical path is host evidence, never resolved on the
    /// Desktop filesystem. Scope the displayed directory back to its
    /// selected alias and check that it denotes this exact issued owner.
    pub(super) fn directory(&self, reply: &Value) -> Result<(String, String), RuntimeError> {
        let physical = reply["ownerDirectory"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        if !Path::new(physical).is_absolute() {
            return Err(RuntimeError::AddressDenied);
        }
        let relative = self.route.relative_wire(physical)?;
        let scoped = self.route.artifact_key(&relative)?;
        let space = self.space_root()?;
        let owner = normalize_repo_relative(&self.target.owner_path, RootMode::Allow)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let expected = if owner == "." || owner.is_empty() {
            space
        } else {
            Path::new(&space).join(owner).to_string_lossy().into_owned()
        };
        if scoped != expected {
            return Err(RuntimeError::AddressDenied);
        }
        Ok((physical.into(), scoped))
    }

    fn space_root(&self) -> Result<String, RuntimeError> {
        match &self.target.space_id {
            None => Ok(self.route.root_key()),
            Some(id) => self
                .route
                .spaces
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(RuntimeError::AddressDenied),
        }
    }

    /// Reuse the same source-version proof as the other native OS actions.
    /// The selected path is the actual current App owner returned by the
    /// authoritative host declaration, never a renderer argument.
    pub(super) async fn owner_directory_proof(
        &self,
        reply: &Value,
    ) -> Result<NativePathProof, RuntimeError> {
        let (directory, _) = self.directory(reply)?;
        let proof = self
            .route
            .native_observed_proof_on(
                &self.client,
                NativeSource::Artifact {
                    owner_root: self.space_root()?,
                    canonical_artifact_path: directory.clone(),
                },
            )
            .await?;
        if proof.path != Path::new(&directory) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(proof)
    }

    pub(super) async fn open(&self) -> Result<Value, RuntimeError> {
        self.inspect(Intent::Open).await
    }
    pub(super) async fn static_source(&self) -> Result<Value, RuntimeError> {
        self.current().await?;
        let target = &self.target;
        self.route
            .issue_local_app_static_on(
                &self.client,
                json!({
                    "projectPath":target.project_path,"spaceId":target.space_id,
                    "targetPath":target.owner_path,"kind":"static_app","itemId":null,
                }),
            )
            .await
    }
    pub(super) async fn status(&self) -> Result<Value, RuntimeError> {
        self.inspect(Intent::Refresh(AppViewRefresh::Status)).await
    }
    pub(super) async fn reconcile(&self) -> Result<Value, RuntimeError> {
        self.inspect(Intent::Refresh(AppViewRefresh::Reconcile))
            .await
    }
    pub(super) async fn control(
        &self,
        action: ProcessControlAction,
    ) -> Result<Value, RuntimeError> {
        self.inspect(Intent::Control(action)).await
    }
}

pub(super) fn browser_url<'a>(reply: &'a Value, expected: &str) -> Result<&'a str, RuntimeError> {
    if reply["runtimeType"] == "static" {
        return Err(RuntimeError::AddressDenied);
    }
    match reply["status"].as_str() {
        Some("ready") => reply["viewportUrl"].as_str(),
        Some("unavailable") => reply["browserUrl"].as_str(),
        _ => None,
    }
    .filter(|url| *url == expected)
    .ok_or(RuntimeError::AddressDenied)
}

pub(super) struct Opening {
    pub(super) connection: LocalAppConnection,
    window: String,
    consumer: String,
    epoch: u64,
    retired: AtomicBool,
    pending_open: AtomicBool,
    static_source: Mutex<Option<String>>,
    operation: tokio::sync::Mutex<()>,
}

impl Opening {
    pub(super) fn new(
        connection: LocalAppConnection,
        window: &str,
        consumer: &str,
        epoch: u64,
    ) -> Self {
        Self {
            connection,
            window: window.into(),
            consumer: consumer.into(),
            epoch,
            retired: AtomicBool::new(false),
            pending_open: AtomicBool::new(false),
            static_source: Mutex::new(None),
            operation: tokio::sync::Mutex::new(()),
        }
    }

    pub(super) async fn current_on(
        &self,
        routes: &RemoteRoutes,
        epoch: u64,
    ) -> Result<(), RuntimeError> {
        if self.retired.load(Ordering::SeqCst)
            || epoch != self.epoch
            || !routes.current(&self.window, &self.connection.route)
        {
            return Err(RuntimeError::AddressDenied);
        }
        self.connection.current().await
    }

    async fn current(&self, app: &AppHandle) -> Result<(), RuntimeError> {
        self.current_on(
            &app.state::<RemoteRoutes>(),
            app.state::<ContentSourceState>().epoch(&self.consumer),
        )
        .await?;
        if app
            .state::<crate::app_windows::AppWindowState>()
            .bound_project_id(&self.window)
            .as_deref()
            != Some(self.connection.route.address.project_id.as_str())
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    fn retire(&self, state: &AppSourceState) {
        self.retired.store(true, Ordering::SeqCst);
        if let Some(source) = self.static_source.lock().unwrap().take() {
            state.revoke(&self.consumer, &source);
        }
    }

    async fn project_inspection(
        &self,
        app: &AppHandle,
        state: &AppSourceState,
        mut reply: Value,
    ) -> Result<Value, RuntimeError> {
        self.current(app).await?;
        let (_, scope) = self.connection.directory(&reply)?;
        reply["ownerDirectory"] = json!(scope);
        // A static App uses the existing exact host WebSources bridge,
        // never a direct path or a process/URL-only viewer.
        let token = if reply["status"] == "metadata" && reply["runtimeType"] == "static" {
            let route = &self.connection.route;
            let result = self.connection.static_source().await;
            match result {
                Ok(value) => {
                    let token = value["capabilityToken"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?
                        .to_owned();
                    if let Err(error) = self.current(app).await {
                        route.release_content_token(&token);
                        return Err(error);
                    }
                    let descriptor: WebSourceDescriptor =
                        serde_json::from_value(value).map_err(|_| {
                            route.release_content_token(&token);
                            RuntimeError::AddressDenied
                        })?;
                    let viewport = state
                        .issue(
                            descriptor,
                            SourceOwner::remote(
                                app,
                                &self.window,
                                &self.consumer,
                                self.epoch,
                                route.clone(),
                            ),
                            Theme::Light,
                        )
                        .await?;
                    if let Err(error) = self.current(app).await {
                        state.revoke(&self.consumer, &viewport.capability_token);
                        return Err(error);
                    }
                    reply["status"] = json!("ready");
                    reply["viewportUrl"] = json!(viewport.viewport_url);
                    reply["capabilityToken"] = json!(viewport.capability_token);
                    Some(viewport.capability_token)
                }
                Err(RuntimeError::Operation { evidence, .. }) => {
                    let reason = evidence["kind"]
                        .as_str()
                        .unwrap_or("static_entry_unavailable");
                    let reason = match reason {
                        "static_public_root_unavailable" => "static_public_root_unavailable",
                        "static_entry_unavailable" => "static_entry_unavailable",
                        _ => "static_entry_unavailable",
                    };
                    if evidence["kind"] == "path_unresolved" {
                        reply = json!({"status":"invalid","ownerDirectory":scope,
                            "diagnostics":[{"code":"path_escape","path":"runtime.publicRoot","message":"static source escapes its owner"}]});
                    } else {
                        reply["status"] = json!("unavailable");
                        reply["reason"] = json!(reason);
                    }
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let previous = {
            let mut source = self.static_source.lock().unwrap();
            if self.retired.load(Ordering::SeqCst) {
                if let Some(token) = token.as_deref() {
                    state.revoke(&self.consumer, token);
                }
                return Err(RuntimeError::AddressDenied);
            }
            std::mem::replace(&mut *source, token)
        };
        if let Some(previous) = previous {
            state.revoke(&self.consumer, &previous);
        }
        self.current(app).await?;
        Ok(reply)
    }

    fn pending(&self, reply: &Value) {
        self.pending_open.store(
            matches!(
                reply["reason"].as_str(),
                Some("missing_app_variables" | "unreadable_app_variables")
            ),
            Ordering::SeqCst,
        );
    }
}

/// Client-side viewer bindings are retired with the same WebView owner as
/// static sources. There is no process hold, cache or secondary process state.
#[derive(Default)]
pub(crate) struct LocalAppViews {
    views: Mutex<HashMap<String, Arc<Opening>>>,
}

impl LocalAppViews {
    pub(crate) async fn open(
        &self,
        app: &AppHandle,
        state: &AppSourceState,
        window: &str,
        consumer: &str,
        epoch: u64,
        target: LocalAppTarget,
        explicit_open: bool,
    ) -> Result<Value, RuntimeError> {
        let route = app
            .state::<RemoteRoutes>()
            .window(window)
            .ok_or(RuntimeError::AddressDenied)?;
        let connection = LocalAppConnection::admit(route, target).await?;
        let opening = Arc::new(Opening::new(connection, window, consumer, epoch));
        opening.current(app).await?;
        let reply = if explicit_open {
            opening.connection.open().await?
        } else {
            opening.connection.reconcile().await?
        };
        opening.pending(&reply);
        let inspection = match opening.project_inspection(app, state, reply).await {
            Ok(reply) => reply,
            Err(error) => {
                opening.retire(state);
                return Err(error);
            }
        };
        let token = self.insert(opening.clone());
        if let Err(error) = opening.current(app).await {
            self.revoke(state, consumer, &token);
            return Err(error);
        }
        Ok(json!({"viewerToken":token,"inspection":inspection}))
    }

    pub(super) fn insert(&self, opening: Arc<Opening>) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        self.views.lock().unwrap().insert(token.clone(), opening);
        token
    }

    pub(super) fn get(&self, consumer: &str, token: &str) -> Result<Arc<Opening>, RuntimeError> {
        self.views
            .lock()
            .unwrap()
            .get(token)
            .filter(|view| view.consumer == consumer)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(crate) async fn refresh(
        &self,
        app: &AppHandle,
        state: &AppSourceState,
        consumer: &str,
        token: &str,
        mut refresh: AppViewRefresh,
    ) -> Result<Value, RuntimeError> {
        let view = self.get(consumer, token)?;
        let _operation = view.operation.lock().await;
        view.current(app).await?;
        if matches!(refresh, AppViewRefresh::RetryOpening)
            && !view.pending_open.load(Ordering::SeqCst)
        {
            refresh = AppViewRefresh::Status;
        }
        let reply = view.connection.inspect(Intent::Refresh(refresh)).await?;
        if !matches!(refresh, AppViewRefresh::Status) || reply["reason"] != "process_not_running" {
            view.pending(&reply);
        }
        view.project_inspection(app, state, reply).await
    }

    pub(crate) async fn control(
        &self,
        app: &AppHandle,
        state: &AppSourceState,
        consumer: &str,
        token: &str,
        action: ProcessControlAction,
    ) -> Result<Value, RuntimeError> {
        let view = self.get(consumer, token)?;
        let _operation = view.operation.lock().await;
        view.current(app).await?;
        let reply = view.connection.control(action).await?;
        view.pending(&reply);
        view.project_inspection(app, state, reply).await
    }

    /// An explicit native action uses freshly admitted host declaration
    /// evidence, not an arbitrary renderer URL or client-resolved directory.
    pub(crate) async fn open_native(
        &self,
        app: &AppHandle,
        consumer: &str,
        token: &str,
        expected_url: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let view = self.get(consumer, token)?;
        let _operation = view.operation.lock().await;
        view.current(app).await?;
        let reply = view.connection.status().await?;
        let directory = if expected_url.is_none() {
            Some(view.connection.owner_directory_proof(&reply).await?)
        } else {
            None
        };
        view.current(app).await?;
        // No channel replacement or window retarget can publish an old
        // endpoint/directory after the final host proof.
        let channel = view.connection.route.state.lock().await;
        view.connection
            .route
            .require_client(&channel, &view.connection.client)?;
        if view.connection.client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        // Hold the publication map until this synchronous native intent is
        // submitted, so a previously revoked lease cannot perform it.
        app.state::<RemoteRoutes>().publish_content_export(
            &view.window,
            Some(&view.connection.route),
            || {
                app.state::<crate::app_windows::AppWindowState>()
                    .with_bound_project(
                        &view.window,
                        &view.connection.route.address.project_id,
                        || {
                            let views = self.views.lock().unwrap();
                            if !views
                                .get(token)
                                .is_some_and(|opening| Arc::ptr_eq(opening, &view))
                                || view.retired.load(Ordering::SeqCst)
                                || app.state::<ContentSourceState>().epoch(consumer) != view.epoch
                            {
                                return Err(RuntimeError::AddressDenied);
                            }
                            if let Some(expected) = expected_url {
                                let url = browser_url(&reply, expected)?;
                                crate::apps::commands::open_browser_url(app, url)
                                    .map_err(|_| RuntimeError::AddressDenied)
                            } else {
                                let path = directory
                                    .as_ref()
                                    .ok_or(RuntimeError::AddressDenied)?
                                    .require_current()?;
                                app.opener()
                                    .open_path(
                                        svode_core::system_path::user_facing_path(path),
                                        None::<&str>,
                                    )
                                    .map_err(|_| RuntimeError::RuntimeUnavailable)
                            }
                        },
                    )
            },
        )
    }

    pub(crate) fn revoke(&self, state: &AppSourceState, consumer: &str, token: &str) {
        let opening = {
            let mut views = self.views.lock().unwrap();
            if views
                .get(token)
                .is_some_and(|view| view.consumer == consumer)
            {
                views.remove(token)
            } else {
                None
            }
        };
        if let Some(opening) = opening {
            opening.retire(state);
        }
    }

    pub(crate) fn release(&self, state: &AppSourceState, consumer: &str) {
        let tokens: Vec<_> = self
            .views
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, view)| view.consumer == consumer)
            .map(|(token, _)| token.clone())
            .collect();
        for token in tokens {
            self.revoke(state, consumer, &token);
        }
    }
}
