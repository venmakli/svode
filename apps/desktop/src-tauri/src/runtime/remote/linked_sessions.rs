//! A window's separately admitted session sources. This is a client lease on
//! the existing runtime owner, not an alternative route for artifact calls.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use svode_runtime::{
    Address, Capability, RuntimeError,
    identity::{ProjectAddress, RuntimeHost},
    stream::Stream,
};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use super::{RemoteProject, RemoteRoutes};
use crate::{
    app_windows::AppWindowState,
    project_runtime::ProjectClaim,
    runtime::{CAPABILITIES, LocalRuntime, identity::EmbeddedHost},
    ssh::catalog::{MachineCatalog, copies::SessionSnapshot},
};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Association {
    group_id: Uuid,
    origin: ProjectAddress,
    target: ProjectAddress,
    #[serde(default)]
    origin_admission: Uuid,
    #[serde(default)]
    target_admission: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum LinkedSessionRequest {
    #[serde(rename = "linked_session_source")]
    Source {
        association: Association,
        passive: bool,
        force: bool,
    },
    #[serde(rename = "linked_session_call")]
    Call {
        lease: Uuid,
        operation: String,
        params: Value,
    },
    #[serde(rename = "linked_session_release")]
    Release { lease: Uuid },
}

#[derive(Default)]
pub(crate) struct LinkedSessions(Mutex<HashMap<Uuid, Arc<Lease>>>);

enum Placement {
    Remote(Arc<RemoteProject>),
    Embedded {
        _claim: Option<ProjectClaim>,
        root: PathBuf,
    },
}

pub(super) struct Lease {
    id: Uuid,
    association: Association,
    window: String,
    epoch: u64,
    origin_copy: Option<u64>,
    consumer: String,
    placement: Placement,
    owner: Mutex<Option<svode_runtime::agent_sessions::CatalogOwner>>,
    retired: tokio::sync::watch::Sender<bool>,
    web_signals: Mutex<Option<std::sync::Weak<svode_runtime::channel::ChannelClient>>>,
}

impl Lease {
    pub(super) fn root(&self) -> String {
        match &self.placement {
            Placement::Remote(route) => route.root_key(),
            Placement::Embedded { root, .. } => root.to_string_lossy().into_owned(),
        }
    }

    pub(super) fn remote(&self) -> Option<&Arc<RemoteProject>> {
        match &self.placement {
            Placement::Remote(route) => Some(route),
            _ => None,
        }
    }

    pub(super) fn embedded_root(&self) -> Option<&Path> {
        match &self.placement {
            Placement::Embedded { root, .. } => Some(root),
            _ => None,
        }
    }
    pub(super) fn consumer(&self) -> &str {
        &self.consumer
    }
    pub(super) fn owner(&self) -> Option<svode_runtime::agent_sessions::CatalogOwner> {
        *self.owner.lock().unwrap()
    }
    pub(super) fn id(&self) -> Uuid {
        self.id
    }

    /// A linked source follows exactly its issuing channel, never a
    /// background reconnect or a second receiver for the same channel.
    pub(super) fn follow_web_signals(
        self: &Arc<Self>,
        app: &AppHandle,
        host: &Arc<RuntimeHost>,
        label: &str,
        client: Arc<svode_runtime::channel::ChannelClient>,
    ) {
        let Some(remote) = self.remote().cloned() else {
            return;
        };
        let mut watched = self.web_signals.lock().unwrap();
        if watched
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|current| Arc::ptr_eq(&current, &client))
        {
            return;
        }
        *watched = Some(Arc::downgrade(&client));
        drop(watched);
        let lease = self.clone();
        let app = app.clone();
        let host = host.clone();
        let label = label.to_owned();
        let mut retired = lease.retired.subscribe();
        tauri::async_runtime::spawn(async move {
            use svode_runtime::channel::SignalNotification;
            tokio::select! {
                _=retired.wait_for(|retired| *retired)=>{},
                _=async {
                    while let Ok(signal) = client.next_signal().await {
                        let SignalNotification::Changed { address, name, evidence } = signal else {
                            if remote.require_client(&*remote.state.lock().await,&client).is_ok() { remote.release_web_content(); }
                            continue;
                        };
                        if name == "project:retired" && address == remote.project_target() {
                            if remote.require_client(&*remote.state.lock().await, &client).is_ok() {
                                remote.release_web_content();
                                client.disconnect();
                            }
                            break;
                        }
                        if name=="content:web-changed" && address==remote.project_target()
                            && app.state::<RemoteRoutes>().linked.current(&app,&host,&lease)
                            && let (Some(token),Some(invalid))=(evidence["capabilityToken"].as_str(),evidence["invalid"].as_bool())
                            && remote.receive_web_signal(token,&client,invalid) {
                            use tauri::Emitter;
                            let _=app.emit_to(&label,crate::apps::WEB_SOURCE_CHANGED_EVENT,evidence);
                        }
                    }
                }=>{},
            }
        });
    }

    fn close(&self, app: &AppHandle) {
        self.retired.send_replace(true);
        app.state::<RemoteRoutes>()
            .session_content
            .retire_lease(app, self.id);
        match &self.placement {
            Placement::Remote(route) => route.close(),
            Placement::Embedded { .. } => {
                app.state::<svode_runtime::content_source::ContentSourceState>()
                    .retire_channel(&self.consumer);
                crate::agent_runtime::release_webview(app, &self.consumer);
                app.state::<svode_runtime::terminal::TerminalManager>()
                    .detach_client(&self.consumer);
            }
        }
    }
}

fn origin_bound(
    app: &AppHandle,
    host: &RuntimeHost,
    window: &str,
    association: &Association,
) -> bool {
    let id = origin_binding_id(host, association);
    app.state::<AppWindowState>()
        .bound_project_id(window)
        .as_deref()
        == Some(&id)
}

fn origin_binding_id(host: &RuntimeHost, association: &Association) -> String {
    if association.origin.machine_id == host.identity().machine.id {
        association.origin.project_id.clone()
    } else {
        crate::runtime::copy_address::project_key(&association.origin)
    }
}

fn associate(
    app: &AppHandle,
    host: &RuntimeHost,
    association: &Association,
) -> Result<(), RuntimeError> {
    app.state::<MachineCatalog>()
        .linked_member(
            host,
            association.group_id,
            &association.origin,
            &association.target,
            association.origin_admission,
            association.target_admission,
        )
        .map_err(|_| RuntimeError::AddressDenied)
}

/// An unavailable artifact copy does not admit a new session action, even
/// when a linked runtime is reachable. No connection is started here; an
/// already admitted B operation and its custody keep their own lifetime.
async fn artifact_available(app: &AppHandle, host: &RuntimeHost, lease: &Lease) -> bool {
    let route = app.state::<RemoteRoutes>().window(&lease.window);
    if let Some(route) = route {
        if route.address != lease.association.origin || route.can_connect().is_err() {
            return false;
        }
        let state = route.state.lock().await;
        return state
            .client
            .as_ref()
            .is_some_and(|client| !client.is_closed());
    }
    lease.association.origin.machine_id == host.identity().machine.id
        && host
            .resolve_project(&lease.association.origin)
            .is_ok_and(|entry| {
                Path::new(&entry.path).is_dir()
                    && !app.state::<RemoteRoutes>().separate(Path::new(&entry.path))
            })
}
fn requires_active_artifacts(operation: &str) -> bool {
    !matches!(
        operation,
        "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status"
            | "list_spaces"
            | "agent_runtime_unsubscribe"
            | "terminal_unsubscribe"
            | "agent_runtime_release_session"
            | "agent_runtime_release_draft"
            | "agent_sessions_release_catalog"
    )
}

impl LinkedSessions {
    fn get(&self, window: &str, id: Uuid) -> Result<Arc<Lease>, RuntimeError> {
        self.0
            .lock()
            .unwrap()
            .get(&id)
            .filter(|lease| lease.window == window)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(super) async fn admit_session_source(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        window: &str,
        id: Uuid,
        root: &str,
    ) -> Result<Arc<Lease>, RuntimeError> {
        let lease = self.get(window, id)?;
        if lease.root() != root
            || lease.owner().is_none()
            || !self.current(app, host, &lease)
            || !artifact_available(app, host, &lease).await
            || !self.current(app, host, &lease)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(lease)
    }

    pub(super) fn source_current(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        lease: &Lease,
        owner: svode_runtime::agent_sessions::CatalogOwner,
    ) -> bool {
        self.current(app, host, lease) && lease.owner() == Some(owner)
    }

    /// Serialize device publication with exact lease and membership retirement.
    pub(super) fn with_current_source<T>(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        lease: &Lease,
        owner: svode_runtime::agent_sessions::CatalogOwner,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let leases = self.0.lock().unwrap();
        if *lease.retired.borrow()
            || !leases
                .get(&lease.id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), lease))
            || lease.owner() != Some(owner)
            || !origin_bound(app, host, &lease.window, &lease.association)
            || app
                .state::<RemoteRoutes>()
                .window(&lease.window)
                .and_then(|route| route.copy_session())
                != lease.origin_copy
            || app
                .state::<svode_runtime::content_source::ContentSourceState>()
                .epoch(&lease.window)
                != lease.epoch
        {
            return Err(RuntimeError::AddressDenied);
        }
        let association = &lease.association;
        let routes = app.state::<RemoteRoutes>();
        let artifacts = routes.window(&lease.window);
        if artifacts.as_ref().and_then(|route| route.copy_session()) != lease.origin_copy {
            return Err(RuntimeError::AddressDenied);
        }
        routes.publish_content_export(&lease.window, artifacts.as_deref(), || {
            app.state::<AppWindowState>().with_bound_project(
                &lease.window,
                &origin_binding_id(host, association),
                || {
                    app.state::<MachineCatalog>().with_linked_member(
                        host,
                        association.group_id,
                        &association.origin,
                        &association.target,
                        association.origin_admission,
                        association.target_admission,
                        action,
                    )
                },
            )
        })
    }

    pub(super) async fn admitted_remote(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        window: &str,
        id: Uuid,
        root: &str,
        expected_participant: Option<Uuid>,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let lease = self.get(window, id)?;
        if !self.current(app, host, &lease)
            || lease.root() != root
            || expected_participant.is_none()
            || lease
                .owner
                .lock()
                .unwrap()
                .as_ref()
                .map(|owner| owner.participant_id)
                != expected_participant
        {
            return Err(RuntimeError::AddressDenied);
        }
        if !artifact_available(app, host, &lease).await || !self.current(app, host, &lease) {
            return Err(RuntimeError::AddressDenied);
        }
        lease.remote().cloned().ok_or(RuntimeError::AddressDenied)
    }

    pub(super) fn remote_current(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        window: &str,
        id: Uuid,
        route: &Arc<RemoteProject>,
    ) -> bool {
        self.get(window, id).is_ok_and(|lease| {
            self.current(app, host, &lease)
                && lease
                    .remote()
                    .is_some_and(|current| Arc::ptr_eq(current, route))
        })
    }

    fn current(&self, app: &AppHandle, host: &RuntimeHost, lease: &Lease) -> bool {
        !*lease.retired.borrow()
            && self
                .0
                .lock()
                .unwrap()
                .get(&lease.id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), lease))
            && origin_bound(app, host, &lease.window, &lease.association)
            && app
                .state::<RemoteRoutes>()
                .window(&lease.window)
                .and_then(|route| route.copy_session())
                == lease.origin_copy
            && app
                .state::<svode_runtime::content_source::ContentSourceState>()
                .epoch(&lease.window)
                == lease.epoch
            && associate(app, host, &lease.association).is_ok()
    }

    fn retire(&self, app: &AppHandle, matches: impl Fn(&Lease) -> bool) {
        let mut leases = self.0.lock().unwrap();
        leases.retain(|_, lease| {
            if matches(lease) {
                lease.close(app);
                false
            } else {
                true
            }
        });
    }

    pub(crate) fn release_window(&self, app: &AppHandle, window: &str) {
        self.retire(app, |lease| lease.window == window);
        app.state::<RemoteRoutes>()
            .session_content
            .retire_window(app, window);
    }

    pub(crate) fn retire_unlinked(&self, app: &AppHandle, host: &RuntimeHost) {
        self.retire(app, |lease| {
            associate(app, host, &lease.association).is_err()
        });
    }

    pub(crate) fn local_consumer_current(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        consumer: &str,
        project: &str,
    ) -> bool {
        let lease = self
            .0
            .lock()
            .unwrap()
            .values()
            .find(|lease| lease.consumer == consumer)
            .cloned();
        lease.is_some_and(|lease| {
            matches!(&lease.placement, Placement::Embedded { .. })
                && lease.association.target.project_id == project
                && self.current(app, host, &lease)
        })
    }

    pub(super) fn remotes(&self) -> Vec<Arc<RemoteProject>> {
        self.0
            .lock()
            .unwrap()
            .values()
            .filter_map(|lease| lease.remote().cloned())
            .collect()
    }

    async fn acquire(
        &self,
        app: &AppHandle,
        host: &RuntimeHost,
        window: &str,
        epoch: u64,
        association: &Association,
    ) -> Result<Arc<Lease>, RuntimeError> {
        associate(app, host, association)?;
        if !origin_bound(app, host, window, association) || association.origin == association.target
        {
            return Err(RuntimeError::AddressDenied);
        }
        let origin_copy = app
            .state::<RemoteRoutes>()
            .window(window)
            .and_then(|route| route.copy_session());
        self.retire(app, |lease| {
            lease.window == window && (lease.epoch != epoch || lease.origin_copy != origin_copy)
        });
        if let Some(lease) = self
            .0
            .lock()
            .unwrap()
            .values()
            .find(|lease| {
                lease.window == window && lease.epoch == epoch && &lease.association == association
            })
            .cloned()
        {
            return Ok(lease);
        }
        let placement = placement(app, host, association, false).await?;
        let id = Uuid::new_v4();
        let lease = Arc::new(Lease {
            id,
            association: association.clone(),
            window: window.to_owned(),
            epoch,
            origin_copy,
            consumer: format!("linked-session:{id}"),
            placement,
            owner: Mutex::new(None),
            retired: tokio::sync::watch::channel(false).0,
            web_signals: Default::default(),
        });
        let mut leases = self.0.lock().unwrap();
        if associate(app, host, association).is_err()
            || !origin_bound(app, host, window, association)
            || app
                .state::<RemoteRoutes>()
                .window(window)
                .and_then(|route| route.copy_session())
                != origin_copy
            || app
                .state::<svode_runtime::content_source::ContentSourceState>()
                .epoch(window)
                != epoch
        {
            lease.close(app);
            return Err(RuntimeError::RuntimeRestarted);
        }
        if let Some(existing) = leases.values().find(|other| {
            other.window == window && other.epoch == epoch && &other.association == association
        }) {
            lease.close(app);
            return Ok(existing.clone());
        }
        leases.insert(id, lease.clone());
        Ok(lease)
    }
}

pub(in crate::runtime) fn saved_remote_route(
    app: &AppHandle,
    host: &RuntimeHost,
    key: &str,
) -> Result<Arc<RemoteProject>, RuntimeError> {
    let (_, address) = app
        .state::<MachineCatalog>()
        .saved_project(key)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let routes = app.state::<RemoteRoutes>();
    match routes.passive_project_copy(key) {
        Ok(route) => Ok(route),
        Err(_) => routes.joined_session_copy(
            address.clone(),
            crate::ssh::linked_session_connector(app.clone(), host, address.machine_id),
        ),
    }
}

async fn placement(
    app: &AppHandle,
    host: &RuntimeHost,
    association: &Association,
    passive: bool,
) -> Result<Placement, RuntimeError> {
    if association.target.machine_id != host.identity().machine.id {
        let key = crate::runtime::copy_address::project_key(&association.target);
        return Ok(Placement::Remote(saved_remote_route(app, host, &key)?));
    }
    let entry = host
        .resolve_project(&association.target)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let root = std::fs::canonicalize(&entry.path).map_err(|_| RuntimeError::AddressDenied)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if passive {
            let owner = app.state::<EmbeddedHost>().local_owner().await?.clone();
            if owner
                .project_owner(&root)
                .map_err(crate::AppError::from)?
                .is_none_or(|evidence| {
                    evidence.placement == svode_runtime::local::Placement::Desktop
                })
            {
                if app.state::<RemoteRoutes>().separate(&root) {
                    return Err(RuntimeError::RemoteConnectionUnavailable);
                }
                return Ok(Placement::Embedded { _claim: None, root });
            }
        }
        match super::open(app, &entry).await? {
            super::Opening::Remote(route) => Ok(Placement::Remote(route)),
            super::Opening::Embedded(claim) => {
                if app.state::<RemoteRoutes>().separate(&root) {
                    return Err(RuntimeError::RemoteConnectionUnavailable);
                }
                Ok(Placement::Embedded {
                    _claim: Some(claim),
                    root,
                })
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Ok(Placement::Embedded { _claim: None, root })
}

fn allowed(operation: &str) -> bool {
    matches!(
        operation,
        "list_spaces"
            | "search_project_files"
            | "search_project_pages_by_title"
            | "project_path_kind"
            | "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status"
            | "agent_sessions_hold_catalog"
            | "agent_sessions_release_catalog"
            | "agent_sessions_raise_catalog"
            | "agent_sessions_reenter"
            | "agent_runtime_subscribe"
            | "agent_runtime_unsubscribe"
            | "agent_runtime_detail"
            | "agent_runtime_media"
            | "agent_runtime_prompt"
            | "agent_runtime_set_setting"
            | "agent_runtime_cancel"
            | "agent_runtime_answer"
            | "agent_runtime_check"
            | "agent_runtime_hold_draft"
            | "agent_runtime_release_draft"
            | "agent_runtime_last_declarations"
            | "agent_runtime_start_session"
            | "agent_runtime_open_session"
            | "agent_runtime_release_session"
            | "agent_setup_chat_agents"
            | "agent_default_get"
            | "agent_default_set"
            | "terminal_spawn_session"
            | "terminal_register_agent_session"
            | "terminal_subscribe"
            | "terminal_unsubscribe"
            | "terminal_write"
            | "terminal_resize"
            | "terminal_kill"
            | "terminal_takeover"
            | "terminal_prepare_paths"
            | "terminal_prepare_resource_paths"
    )
}

fn registered_under(
    host: &RuntimeHost,
    project: &ProjectAddress,
    root: &Path,
    path: &Path,
    exact_space: bool,
) -> bool {
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let Ok(entry) = host.resolve_project(project) else {
        return false;
    };
    if Path::new(&entry.path).canonicalize().ok().as_deref() != Some(root) {
        return false;
    }
    let Ok(registry) = host.projects() else {
        return false;
    };
    let owning = registry
        .spaces
        .into_iter()
        .filter_map(|entry| {
            Path::new(&entry.path)
                .canonicalize()
                .ok()
                .map(|canonical| (entry.id, canonical))
        })
        .filter(|(_, canonical)| path.starts_with(canonical))
        .max_by_key(|(_, canonical)| canonical.components().count());
    if owning.is_none_or(|(id, _)| id != project.project_id) {
        return false;
    }
    if !exact_space || path == root {
        return true;
    }
    svode_runtime::project_details::list_spaces(root).is_ok_and(|spaces| {
        spaces
            .iter()
            .any(|space| Path::new(&space.path).canonicalize().ok().as_ref() == Some(&path))
    })
}

async fn dispatch(
    app: &AppHandle,
    host: &Arc<RuntimeHost>,
    lease: &Lease,
    operation: &str,
    params: Value,
    stream: Option<Stream>,
) -> Result<Value, RuntimeError> {
    let mut retired = lease.retired.subscribe();
    tokio::select! {biased;_=retired.wait_for(|retired|*retired)=>Err(RuntimeError::RuntimeRestarted),result=dispatch_call(app,host,lease,operation,params,stream)=>result}
}

async fn dispatch_call(
    app: &AppHandle,
    host: &Arc<RuntimeHost>,
    lease: &Lease,
    operation: &str,
    mut params: Value,
    stream: Option<Stream>,
) -> Result<Value, RuntimeError> {
    if !allowed(operation) {
        return Err(RuntimeError::CapabilityUnavailable);
    }
    // Always name the exact selected project for optional project arguments.
    let root = lease.root();
    if matches!(
        operation,
        "agent_runtime_detail"
            | "agent_runtime_media"
            | "agent_runtime_prompt"
            | "agent_runtime_set_setting"
            | "agent_runtime_cancel"
            | "agent_runtime_answer"
            | "agent_runtime_release_session"
            | "agent_runtime_hold_draft"
            | "agent_runtime_start_session"
    ) {
        let project = &mut params["projectPath"];
        if project.is_null() {
            *project = json!(root);
        }
    }
    match &lease.placement {
        Placement::Remote(route) => {
            let allowed =
                svode_runtime::inspect_operation(operation, &params, |address, routing| {
                    route.matches(&address, routing)
                })?;
            // Positioned terminal subscriptions have explicit PTY addresses
            // decoded by their existing owner; never use a host fallback.
            if !allowed {
                return Err(RuntimeError::AddressDenied);
            }
            route.call(operation, params, stream).await
        }
        Placement::Embedded { root, .. } => {
            let valid =
                svode_runtime::inspect_operation(operation, &params, |address, routing| {
                    match address {
                        Address::Host => matches!(
                            routing.capability,
                            Capability::AgentSessions
                                | Capability::DeviceAgents
                                | Capability::Terminals
                        ),
                        Address::Project(path) => {
                            Path::new(path) == root
                                && registered_under(
                                    host,
                                    &lease.association.target,
                                    root,
                                    root,
                                    true,
                                )
                        }
                        Address::AgentWorkdir(path) => {
                            registered_under(host, &lease.association.target, root, path, true)
                        }
                        Address::Space { space, project } => {
                            project.is_none_or(|path| Path::new(path) == root)
                                && registered_under(
                                    host,
                                    &lease.association.target,
                                    root,
                                    Path::new(space),
                                    true,
                                )
                        }
                        _ => false,
                    }
                })?;
            if !valid {
                return Err(RuntimeError::AddressDenied);
            }
            if let Some(session) = params.get("session") {
                let key: svode_agents::identity::SessionKey = super::decode(session.clone())?;
                let origin = svode_runtime::agent_sessions::session_origin_project(host, &key)?;
                let owns = match origin {
                    Some(project) => project == lease.association.target.project_id,
                    None => app
                        .state::<Arc<svode_agents::host::sessions::AgentSessionHost>>()
                        .runtime()
                        .session_workdir(&key)
                        .ok()
                        .and_then(|cwd| cwd.canonicalize().ok())
                        .is_some_and(|cwd| {
                            registered_under(host, &lease.association.target, root, &cwd, false)
                        }),
                };
                if !owns {
                    return Err(RuntimeError::AddressDenied);
                }
            }
            let connection = host.embedded_connection();
            let work = host.embedded_version_work(
                &crate::git::delivery::runtime(app),
                &connection,
                operation,
                &params,
            )?;
            let local = LocalRuntime {
                app,
                host,
                webview_label: &lease.consumer,
                window_label: &lease.consumer,
                source_epoch: lease.epoch,
                stream,
                subscriber: None,
            };
            let result = svode_runtime::identity::scope_version_work(
                work,
                svode_runtime::dispatch(&connection, &local, CAPABILITIES, operation, params),
            )
            .await?;
            serde_json::from_str(&result).map_err(|error| RuntimeError::ResponseEncoding {
                message: error.to_string(),
            })
        }
    }
}

fn complete(result: &Value) -> bool {
    result["status"] == "ok"
        && result["cache"]["mode"] == "current"
        && result["sources"].as_array().is_some_and(|sources| {
            !sources.is_empty() && sources.iter().all(|source| source["status"] == "ok")
        })
}

fn metadata(mut result: Value) -> Value {
    if let Some(sources) = result["sources"].as_array_mut() {
        for source in sources {
            if let Some(source) = source.as_object_mut() {
                source.insert("diagnostics".into(), json!([]));
            }
        }
    }
    for key in [
        "pendingTerminals",
        "terminalInstanceId",
        "agentTerminalsWithoutSession",
    ] {
        result.as_object_mut().unwrap().remove(key);
    }
    if let Some(rows) = result["sessions"].as_array_mut() {
        for row in rows {
            if let Some(row) = row.as_object_mut() {
                row.remove("resumeCommand");
                if row
                    .get("runtime")
                    .is_some_and(|runtime| runtime["ptyId"].is_string() && runtime["live"] == true)
                {
                    row.insert("sourceHadTerminal".into(), json!(true));
                }
                if let Some(runtime) = row.get_mut("runtime").and_then(Value::as_object_mut) {
                    for key in ["ptyId", "pid", "acpSession"] {
                        runtime.remove(key);
                    }
                }
            }
        }
    }
    result
}

impl LinkedSessionRequest {
    pub(in crate::runtime) async fn handle(
        self,
        app: &AppHandle,
        window: &str,
        epoch: u64,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        let host = app.state::<EmbeddedHost>().get().await?.clone();
        let routes = app.state::<RemoteRoutes>();
        let linked = &routes.linked;
        match self {
            Self::Release { lease } => {
                linked.retire(app, |entry| entry.id == lease && entry.window == window);
                Ok(Value::Null)
            }
            Self::Call {
                lease,
                operation,
                params,
            } => {
                let lease = linked.get(window, lease)?;
                if !linked.current(app, &host, &lease) {
                    return Err(RuntimeError::AddressDenied);
                }
                if requires_active_artifacts(&operation)
                    && !artifact_available(app, &host, &lease).await
                {
                    return Err(RuntimeError::RemoteConnectionUnavailable);
                }
                if !linked.current(app, &host, &lease) {
                    return Err(RuntimeError::AddressDenied);
                }
                let stream = stream.map(|stream| {
                    let retired = lease.retired.subscribe();
                    Stream::new(move |json| {
                        !*retired.borrow()
                            && serde_json::from_str::<Value>(&json)
                                .is_ok_and(|value| stream.send(value))
                    })
                });
                let result = dispatch(app, &host, &lease, &operation, params, stream).await;
                if !linked.current(app, &host, &lease) {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                result
            }
            Self::Source {
                association,
                passive,
                force,
            } => {
                associate(app, &host, &association)?;
                let catalog = app.state::<MachineCatalog>();
                let mut snapshot = catalog
                    .session_snapshot(
                        &host,
                        association.group_id,
                        &association.origin,
                        &association.target,
                        association.origin_admission,
                        association.target_admission,
                    )
                    .map_err(|_| RuntimeError::AddressDenied)?;
                let lease = if passive {
                    // Saved Home reads never retain a lease or start an agent.
                    let placement = placement(app, &host, &association, true).await;
                    placement.map(|placement| {
                        Arc::new(Lease {
                            id: Uuid::new_v4(),
                            consumer: format!("saved-session:{}", Uuid::new_v4()),
                            window: window.to_owned(),
                            epoch,
                            origin_copy: None,
                            association: association.clone(),
                            placement,
                            owner: Mutex::new(None),
                            retired: tokio::sync::watch::channel(false).0,
                            web_signals: Default::default(),
                        })
                    })
                } else {
                    linked
                        .acquire(app, &host, window, epoch, &association)
                        .await
                };
                let result = async {
                    let lease=lease.as_ref().map_err(Clone::clone)?;
                    if !passive&&!linked.current(app,&host,lease){return Err(RuntimeError::RuntimeRestarted);}
                    let operation = if passive { "agent_sessions_list_saved" } else if force { "agent_sessions_refresh" } else { "agent_sessions_list" };
                    let list = dispatch(app, &host, lease, operation, json!({"projectPath": lease.root()}), None).await?;
                    let owner: svode_runtime::agent_sessions::CatalogOwner = super::decode(list["owner"].clone())?;
                    if owner.machine_id != association.target.machine_id { return Err(RuntimeError::AddressDenied); }
                    if snapshot.as_ref().is_some_and(|prior|prior.owner!=owner){
                        catalog.retire_session_snapshot(&host,association.group_id,&association.origin,&association.target,association.origin_admission,association.target_admission,Some(owner)).map_err(|_|RuntimeError::AddressDenied)?;
                        snapshot=None;
                    }
                    *lease.owner.lock().unwrap() = Some(owner);
                    let spaces = if passive { Value::Null } else { dispatch(app, &host, lease, "list_spaces", json!({"spacePath": lease.root()}), None).await? };
                    if !passive && !linked.current(app, &host, lease) { return Err(RuntimeError::RuntimeRestarted); }
                    if complete(&list) {
                        catalog.save_session_snapshot(&host, association.group_id, &association.origin, SessionSnapshot { address: association.target.clone(), owner, result: metadata(list.clone()) },association.origin_admission,association.target_admission).map_err(|_| RuntimeError::AddressDenied)?;
                    }
                    let (generation,instance) = if let Some(remote)=lease.remote(){
                        let state=remote.state.lock().await;
                        if state.client.as_ref().is_none_or(|client|client.is_closed()||(list["terminalInstanceId"].is_string()&&list["terminalInstanceId"]!=serde_json::json!(client.hello().instance_id))){return Err(RuntimeError::RuntimeRestarted);}
                        (state.generation,state.client.as_ref().unwrap().hello().instance_id)
                    }else{(0,host.identity().instance_id)};
                    let capabilities = lease.remote().map(|remote| remote.connection_state.lock().unwrap().capabilities.clone()).unwrap_or_else(|| CAPABILITIES.to_vec());
                    let previous = snapshot.as_ref().filter(|prior| prior.owner == owner).map(|prior| &prior.result);
                    Ok::<_, RuntimeError>(json!({"lease":if passive { None } else { Some(lease.id) },"projectPath":lease.root(),"list":list,"spaces":spaces,"snapshot":previous,"capabilities":capabilities,"generation":generation,"instanceId":instance,"available":true}))
                }.await;
                if passive && let Ok(lease) = &lease {
                    lease.close(app);
                }
                associate(app, &host, &association)?;
                match result {
                    Ok(result) => Ok(result),
                    Err(error) => {
                        let denied = matches!(error, RuntimeError::AddressDenied);
                        if denied {
                            catalog
                                .retire_session_snapshot(
                                    &host,
                                    association.group_id,
                                    &association.origin,
                                    &association.target,
                                    association.origin_admission,
                                    association.target_admission,
                                    None,
                                )
                                .map_err(|_| RuntimeError::AddressDenied)?;
                        }
                        Ok(
                            json!({"available":false,"lease":if passive{None}else{lease.as_ref().ok().map(|lease|lease.id)},"projectPath":lease.as_ref().ok().map(|lease|lease.root()),"snapshot":if denied{None}else{snapshot.map(|snapshot|snapshot.result)},"error":match error {RuntimeError::CapabilityUnavailable=>"capabilityUnavailable",RuntimeError::AddressDenied=>"addressDenied",_=>"unavailable"}}),
                        )
                    }
                }
            }
        }
    }
}

/// One request-scoped permission to transport inert session references.
/// This is a Desktop proof, never a renderer parameter or a session route.
pub(in crate::runtime) struct NavigationAdmission {
    origin: ProjectAddress,
    operation: String,
    request: Value,
    references: Vec<NavigationReference>,
    embedded: Option<Value>,
    current: Box<dyn Fn() -> Result<(), RuntimeError> + Send + Sync>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NavigationReference {
    kind: &'static str,
    key: String,
    address: ProjectAddress,
    participant: Uuid,
}

type NavigationOwner = svode_runtime::agent_sessions::CatalogOwner;
type MembershipProof = (Association, NavigationOwner);

impl NavigationAdmission {
    pub(super) fn require_request(
        &self,
        origin: &ProjectAddress,
        operation: &str,
        params: &Value,
    ) -> Result<(), RuntimeError> {
        if &self.origin != origin || self.operation != operation || &self.request != params {
            return Err(RuntimeError::AddressDenied);
        }
        self.require_current()
    }

    pub(in crate::runtime) fn require_current(&self) -> Result<(), RuntimeError> {
        (self.current)()
    }

    pub(super) fn permits_reference(
        &self,
        origin: &ProjectAddress,
        operation: &str,
        kind: &str,
        key: &str,
    ) -> bool {
        &self.origin == origin
            && self.operation == operation
            && self
                .references
                .iter()
                .any(|entry| entry.kind == kind && entry.key == key)
    }

    pub(in crate::runtime) fn embedded_params(
        &self,
        operation: &str,
        params: &Value,
    ) -> Result<Value, RuntimeError> {
        if self.operation != operation || &self.request != params {
            return Err(RuntimeError::AddressDenied);
        }
        self.require_current()?;
        self.embedded.clone().ok_or(RuntimeError::AddressDenied)
    }
}

fn visit_navigation_keys(
    params: &mut Value,
    mut visit: impl FnMut(&mut Value) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if let Some(item) = params.get_mut("item") {
        visit(&mut item["key"])?;
    }
    if let Some(before) = params.get_mut("before") {
        visit(before)?;
    }
    if let Some(array) = params.get_mut("keys").and_then(Value::as_array_mut) {
        for key in array {
            visit(key)?;
        }
    }
    Ok(())
}

fn navigation_kind(key: &Value) -> Option<(&'static str, &'static str)> {
    match key["kind"].as_str() {
        Some("session") => Some(("catalog-session", "sessionId")),
        Some("sessionLaunch") => Some(("session-launch", "launchId")),
        _ => None,
    }
}

fn collect_navigation_references(
    params: &Value,
) -> Result<(Vec<NavigationReference>, Value), RuntimeError> {
    let mut clean = params.clone();
    let mut references = Vec::new();
    visit_navigation_keys(&mut clean, |key| {
        let Some((kind, field)) = navigation_kind(key) else {
            return Ok(());
        };
        if let Some(id) = key[field]
            .as_str()
            .filter(|id| crate::runtime::copy_address::is_remote_key(id))
        {
            let (address, participant) =
                crate::runtime::copy_address::navigation_session_ref(id, kind)
                    .ok_or(RuntimeError::AddressDenied)?;
            references.push(NavigationReference {
                kind,
                key: id.to_owned(),
                address,
                participant,
            });
            key[field] = json!("session-reference");
        }
        Ok(())
    })?;
    Ok((references, clean))
}

fn removal(operation: &str) -> bool {
    matches!(
        operation,
        "navigation_unpin" | "navigation_unkeep" | "navigation_forget"
    )
}

/// Capture exact member admissions from the explicit association. A
/// removal of inert metadata is intentionally independent of membership.
/// Own local references must match the authenticated participant.
fn navigation_memberships(
    origin: &ProjectAddress,
    own_local: Option<Uuid>,
    operation: &str,
    references: &[NavigationReference],
    group: Option<&crate::ssh::catalog::copies::CopyGroupView>,
) -> Result<Vec<MembershipProof>, RuntimeError> {
    let mut proofs = Vec::new();
    for reference in references {
        if &reference.address == origin {
            if own_local.is_some_and(|owner| owner != reference.participant) {
                return Err(RuntimeError::AddressDenied);
            }
            // The external route checks its own authenticated participant.
            continue;
        }
        if removal(operation) {
            continue;
        }
        let group = group
            .filter(|group| {
                group.members.contains(origin) && group.members.contains(&reference.address)
            })
            .ok_or(RuntimeError::AddressDenied)?;
        proofs.push((
            Association {
                group_id: group.id,
                origin: origin.clone(),
                target: reference.address.clone(),
                origin_admission: group.admission(origin),
                target_admission: group.admission(&reference.address),
            },
            NavigationOwner {
                machine_id: reference.address.machine_id,
                participant_id: reference.participant,
            },
        ));
    }
    Ok(proofs)
}

fn navigation_owner_current(
    app: &AppHandle,
    host: &RuntimeHost,
    window: &str,
    association: &Association,
    owner: NavigationOwner,
) -> Result<(), RuntimeError> {
    associate(app, host, association)?;
    let routes = app.state::<RemoteRoutes>();
    // Clone only candidates under the map lock. current() checks the map
    // and all window/epoch/copy fences itself; never call it under that lock.
    let candidates = routes
        .linked
        .0
        .lock()
        .unwrap()
        .values()
        .filter(|lease| lease.window == window && &lease.association == association)
        .cloned()
        .collect::<Vec<_>>();
    let mut live = false;
    for lease in candidates {
        if !routes.linked.current(app, host, &lease) {
            continue;
        }
        if let Some(actual) = *lease.owner.lock().unwrap() {
            if actual != owner {
                return Err(RuntimeError::AddressDenied);
            }
            live = true;
        }
        // If the channel has already authenticated a different owner,
        // neither earlier lease metadata nor snapshots renew that owner.
        if let Some(route) = lease.remote()
            && let Ok(state) = route.state.try_lock()
            && let Some(client) = &state.client
            && !client.is_closed()
            && route.agent_owner(client) != owner
        {
            return Err(RuntimeError::AddressDenied);
        }
    }
    let stored =
        navigation_snapshot_owner(&app.state::<MachineCatalog>(), host, association, owner)?;
    if live || stored {
        Ok(())
    } else {
        Err(RuntimeError::AddressDenied)
    }
}

fn navigation_snapshot_owner(
    catalog: &MachineCatalog,
    host: &RuntimeHost,
    association: &Association,
    owner: NavigationOwner,
) -> Result<bool, RuntimeError> {
    Ok(catalog
        .session_snapshot(
            host,
            association.group_id,
            &association.origin,
            &association.target,
            association.origin_admission,
            association.target_admission,
        )
        .map_err(|_| RuntimeError::AddressDenied)?
        .is_some_and(|snapshot| snapshot.owner == owner))
}

/// Navigation lives at the artifact copy, even when a reference points to
/// a different machine. Only this narrow key field can carry a foreign
/// address; neither the reference nor the group is authority to act on it.
pub(in crate::runtime) async fn validate_navigation(
    app: &AppHandle,
    window: &str,
    operation: &str,
    params: &Value,
) -> Result<Option<NavigationAdmission>, RuntimeError> {
    if !matches!(
        operation,
        "navigation_pin"
            | "navigation_keep"
            | "navigation_unpin"
            | "navigation_unkeep"
            | "navigation_forget"
            | "navigation_retitle"
            | "navigation_describe"
    ) {
        return Ok(None);
    }
    let (references, clean) = collect_navigation_references(params)?;
    if references.is_empty() {
        return Ok(None);
    }
    let host = app.state::<EmbeddedHost>().get().await?.clone();
    let catalog = app.state::<MachineCatalog>();
    let path = params["projectPath"]
        .as_str()
        .ok_or(RuntimeError::AddressDenied)?;
    let origin = if crate::runtime::copy_address::is_remote_key(path) {
        catalog
            .saved_project(path)
            .map_err(|_| RuntimeError::AddressDenied)?
            .1
    } else {
        let canonical = Path::new(path)
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        let entry = host
            .projects()
            .map_err(crate::AppError::from)?
            .spaces
            .into_iter()
            .find(|entry| Path::new(&entry.path).canonicalize().ok().as_ref() == Some(&canonical))
            .ok_or(RuntimeError::AddressDenied)?;
        host.local_project_address(entry.id)
    };
    let own_local = (origin.machine_id == host.identity().machine.id)
        .then_some(host.identity().owner().participant_id);
    let copies = catalog
        .project_copies(&host)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let group = copies
        .groups
        .iter()
        .find(|group| group.members.contains(&origin));
    let app = app.clone();
    let window = window.to_owned();
    admit_navigation(
        origin,
        own_local,
        operation,
        params,
        references,
        clean,
        group,
        move |association, owner| {
            navigation_owner_current(&app, &host, &window, association, owner)
        },
    )
    .map(Some)
}

fn admit_navigation(
    origin: ProjectAddress,
    own_local: Option<Uuid>,
    operation: &str,
    params: &Value,
    references: Vec<NavigationReference>,
    clean: Value,
    group: Option<&crate::ssh::catalog::copies::CopyGroupView>,
    verify: impl Fn(&Association, NavigationOwner) -> Result<(), RuntimeError> + Send + Sync + 'static,
) -> Result<NavigationAdmission, RuntimeError> {
    let proofs = navigation_memberships(&origin, own_local, operation, &references, group)?;
    let embedded =
        if own_local.is_some() && !crate::runtime::copy_address::has_remote_path_argument(&clean) {
            // Preserve ordinary local key identity. A qualified reference to
            // this very owner is normalized only after its participant proof.
            let mut local = params.clone();
            visit_navigation_keys(&mut local, |key| {
                let Some((kind, field)) = navigation_kind(key) else {
                    return Ok(());
                };
                if let Some(reference) = references.iter().find(|entry| {
                    entry.kind == kind
                        && entry.address == origin
                        && key[field].as_str() == Some(entry.key.as_str())
                }) {
                    key[field] = json!(crate::runtime::copy_address::un_related_key(
                        &origin,
                        &format!("{kind}:{}", reference.participant),
                        &reference.key
                    )?);
                }
                Ok(())
            })?;
            Some(local)
        } else {
            None
        };
    let current = Box::new(move || {
        for (association, owner) in &proofs {
            verify(association, *owner)?;
        }
        Ok(())
    });
    let admission = NavigationAdmission {
        origin,
        operation: operation.to_owned(),
        request: params.clone(),
        references,
        embedded,
        current,
    };
    admission.require_current()?;
    Ok(admission)
}

/// Exercise the real membership and durable owner proof without a Desktop
/// window. Only tests may construct an admission this way.
#[cfg(test)]
pub(super) fn admit_navigation_fixture(
    catalog: Arc<MachineCatalog>,
    host: Arc<RuntimeHost>,
    origin: ProjectAddress,
    operation: &str,
    params: &Value,
) -> Result<NavigationAdmission, RuntimeError> {
    let (references, clean) = collect_navigation_references(params)?;
    let own_local = (origin.machine_id == host.identity().machine.id)
        .then_some(host.identity().owner().participant_id);
    let copies = catalog
        .project_copies(&host)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let group = copies
        .groups
        .iter()
        .find(|group| group.members.contains(&origin));
    admit_navigation(
        origin,
        own_local,
        operation,
        params,
        references,
        clean,
        group,
        move |association, owner| {
            catalog
                .linked_member(
                    &host,
                    association.group_id,
                    &association.origin,
                    &association.target,
                    association.origin_admission,
                    association.target_admission,
                )
                .map_err(|_| RuntimeError::AddressDenied)?;
            if navigation_snapshot_owner(&catalog, &host, association, owner)? {
                Ok(())
            } else {
                Err(RuntimeError::AddressDenied)
            }
        },
    )
}

/// Capture association at read admission, never re-associate an old reply.
pub(in crate::runtime) struct ActiveSnapshotProof {
    association: Association,
    project_path: String,
    origin_copy: Option<u64>,
    epoch: u64,
}
pub(in crate::runtime) async fn admit_active_snapshot(
    app: &AppHandle,
    window: &str,
    params: &Value,
    epoch: u64,
) -> Option<ActiveSnapshotProof> {
    let host = app.state::<EmbeddedHost>().get().await.ok()?.clone();
    let id = app.state::<AppWindowState>().bound_project_id(window)?;
    let route = app.state::<RemoteRoutes>().window(window);
    let origin_copy = route.as_ref().and_then(|route| route.copy_session());
    let project_path = params["projectPath"].as_str()?.to_owned();
    let address = if crate::runtime::copy_address::is_remote_key(&id) {
        let route = route?;
        if route.root_key() != project_path {
            return None;
        }
        route.address.clone()
    } else {
        let address = host.local_project_address(id);
        let entry = host.resolve_project(&address).ok()?;
        if Path::new(&project_path).canonicalize().ok()
            != Path::new(&entry.path).canonicalize().ok()
        {
            return None;
        }
        address
    };
    let catalog = app.state::<MachineCatalog>();
    let copies = catalog.project_copies(&host).ok()?;
    let group = copies
        .groups
        .iter()
        .find(|group| group.members.contains(&address))?;
    let token = group.admission(&address);
    let association = Association {
        group_id: group.id,
        origin: address.clone(),
        target: address,
        origin_admission: token,
        target_admission: token,
    };
    if !origin_bound(app, &host, window, &association)
        || app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window)
            != epoch
    {
        return None;
    }
    Some(ActiveSnapshotProof {
        association,
        project_path,
        origin_copy,
        epoch,
    })
}

pub(in crate::runtime) async fn capture_active_snapshot(
    app: &AppHandle,
    window: &str,
    proof: Option<&ActiveSnapshotProof>,
    result: &Value,
) {
    let Some(proof) = proof else { return };
    let Ok(host) = app.state::<EmbeddedHost>().get().await.cloned() else {
        return;
    };
    let association = &proof.association;
    if !origin_bound(app, &host, window, association)
        || associate(app, &host, association).is_err()
        || app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window)
            != proof.epoch
        || app
            .state::<RemoteRoutes>()
            .window(window)
            .and_then(|route| route.copy_session())
            != proof.origin_copy
    {
        return;
    }
    let Some(path) = result["projectPath"].as_str() else {
        return;
    };
    if if crate::runtime::copy_address::is_remote_key(&proof.project_path) {
        path != proof.project_path
    } else {
        Path::new(path).canonicalize().ok() != Path::new(&proof.project_path).canonicalize().ok()
    } {
        return;
    }
    let Ok(owner) =
        super::decode::<svode_runtime::agent_sessions::CatalogOwner>(result["owner"].clone())
    else {
        return;
    };
    if owner.machine_id != association.target.machine_id {
        return;
    }
    let catalog = app.state::<MachineCatalog>();
    if !complete(result) {
        if catalog
            .session_snapshot(
                &host,
                association.group_id,
                &association.origin,
                &association.target,
                association.origin_admission,
                association.target_admission,
            )
            .ok()
            .flatten()
            .is_some_and(|snapshot| snapshot.owner != owner)
        {
            let _ = catalog.retire_session_snapshot(
                &host,
                association.group_id,
                &association.origin,
                &association.target,
                association.origin_admission,
                association.target_admission,
                Some(owner),
            );
        }
        return;
    }
    let _ = catalog.save_session_snapshot(
        &host,
        association.group_id,
        &association.origin,
        SessionSnapshot {
            address: association.target.clone(),
            owner,
            result: metadata(result.clone()),
        },
        association.origin_admission,
        association.target_admission,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn navigation_local_owner_is_checked_and_normalized_without_foreign_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RuntimeHost::open(dir.path()).unwrap());
        let catalog = Arc::new(MachineCatalog::new(dir.path()));
        let origin = host.local_project_address("local".into());
        let owner = host.identity().owner().participant_id;
        let own = crate::runtime::copy_address::related_key(
            &origin,
            &format!("catalog-session:{owner}"),
            "native-session",
        );
        let request = json!({"projectPath":"/local","item":{"key":{"kind":"session","sessionId":own},"title":"Own"}});
        let permit = admit_navigation_fixture(
            catalog.clone(),
            host.clone(),
            origin.clone(),
            "navigation_pin",
            &request,
        )
        .unwrap();
        let normalized = permit.embedded_params("navigation_pin", &request).unwrap();
        assert_eq!(normalized["item"]["key"]["sessionId"], "native-session");
        let mut wrong = request.clone();
        wrong["item"]["key"]["sessionId"] = json!(crate::runtime::copy_address::related_key(
            &origin,
            &format!("catalog-session:{}", Uuid::new_v4()),
            "native-session"
        ));
        assert!(
            admit_navigation_fixture(
                catalog.clone(),
                host.clone(),
                origin.clone(),
                "navigation_pin",
                &wrong
            )
            .is_err()
        );
        assert!(permit.embedded_params("navigation_pin", &wrong).is_err());

        let foreign = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "foreign".into(),
        };
        let launch = crate::runtime::copy_address::related_key(
            &foreign,
            &format!("session-launch:{owner}"),
            "launch",
        );
        let unpin =
            json!({"projectPath":"/local","keys":[{"kind":"sessionLaunch","launchId":launch}]});
        let removal = admit_navigation_fixture(
            catalog.clone(),
            host.clone(),
            origin.clone(),
            "navigation_unpin",
            &unpin,
        )
        .unwrap();
        assert_eq!(
            removal.embedded_params("navigation_unpin", &unpin).unwrap(),
            unpin
        );
        assert!(removal.embedded_params("navigation_pin", &unpin).is_err());
        let malformed = json!({"projectPath":"/local","item":{"key":{"kind":"session","sessionId":launch},"title":"Wrong kind"}});
        assert!(
            admit_navigation_fixture(catalog, host, origin, "navigation_pin", &malformed).is_err()
        );
    }
    #[test]
    fn linked_session_wire_tags_remain_distinct_from_generic_runtime_calls() {
        use crate::runtime::window_connection::DesktopRequest;
        let id = Uuid::new_v4();
        let address = json!({"machineId":id,"projectId":"project"});
        let source = json!({"type":"linked_session_source","association":{
            "groupId":id,"origin":address,"target":address,
            "originAdmission":id,"targetAdmission":id
        },"passive":false,"force":true});
        assert!(matches!(
            serde_json::from_value::<DesktopRequest>(source).unwrap(),
            DesktopRequest::LinkedSession(LinkedSessionRequest::Source { force: true, .. })
        ));
        assert!(matches!(
            serde_json::from_value::<DesktopRequest>(json!({
                "type":"linked_session_call","lease":id,"operation":"agent_runtime_answer","params":{}
            })).unwrap(),
            DesktopRequest::LinkedSession(LinkedSessionRequest::Call { lease, .. }) if lease == id
        ));
        assert!(matches!(
            serde_json::from_value::<DesktopRequest>(json!({"type":"linked_session_release","lease":id})).unwrap(),
            DesktopRequest::LinkedSession(LinkedSessionRequest::Release { lease }) if lease == id
        ));
    }
    #[test]
    fn linked_sessions_require_registered_space_and_deepest_project() {
        let config = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(config.path()).unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        svode_core::project::scaffold::scaffold(
            &root,
            "Root",
            "",
            "",
            svode_core::project::scaffold::Storage::Own,
        )
        .unwrap();
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        svode_core::project::scaffold::scaffold(
            &nested,
            "Nested",
            "",
            "",
            svode_core::project::scaffold::Storage::Own,
        )
        .unwrap();
        let ordinary = root.join("ordinary");
        std::fs::create_dir_all(&ordinary).unwrap();
        for (id, path) in [("root", &root), ("nested", &nested)] {
            svode_core::project::registry::add(config.path(), id, path.to_str().unwrap()).unwrap();
        }
        let address = host.local_project_address("root".into());
        let canonical = root.canonicalize().unwrap();
        assert!(registered_under(&host, &address, &canonical, &root, true));
        assert!(registered_under(
            &host, &address, &canonical, &ordinary, false
        ));
        assert!(!registered_under(
            &host, &address, &canonical, &ordinary, true
        ));
        assert!(!registered_under(
            &host, &address, &canonical, &nested, false
        ));
        assert!(allowed("agent_runtime_answer"));
        assert!(!allowed("write_page_body"));
        assert!(!allowed("git_sync"));
    }
    #[test]
    fn snapshots_strip_live_resources_but_keep_last_status() {
        let value = json!({"status":"ok","cache":{"mode":"current"},"sources":[{"status":"ok"}],"pendingTerminals":[{"ptyId":"pending"}],"sessions":[{"id":"session","status":{"state":"waiting"},"resumeCommand":{"args":["secret"]},"runtime":{"ptyId":"pty","pid":123,"live":true,"acpSession":{"agent":"fixture"}}}]});
        assert!(complete(&value));
        let snapshot = metadata(value);
        let row = &snapshot["sessions"][0];
        assert_eq!(row["status"]["state"], "waiting");
        assert_eq!(row["sourceHadTerminal"], true);
        assert!(row["runtime"]["ptyId"].is_null());
        assert!(row["resumeCommand"].is_null());
        assert!(snapshot["pendingTerminals"].is_null());
    }
}
