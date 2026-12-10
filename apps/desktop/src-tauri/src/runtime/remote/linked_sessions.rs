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
    ssh::catalog::{
        MachineCatalog,
        copies::{CopyContext, CopyFacts, SessionSnapshot},
    },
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
        #[serde(default)]
        activate: bool,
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
    origin_route: Option<Arc<RemoteProject>>,
    context: CopyContext,
    consumer: String,
    placement: Placement,
    owner: Mutex<Option<svode_runtime::agent_sessions::CatalogOwner>>,
    retired: tokio::sync::watch::Sender<bool>,
    web_signals: Mutex<Option<std::sync::Weak<svode_runtime::channel::ChannelClient>>>,
}

impl Lease {
    fn new(
        context: CopyContext,
        association: Association,
        window: String,
        epoch: u64,
        origin_route: Option<Arc<RemoteProject>>,
        placement: Placement,
    ) -> Self {
        let id = Uuid::new_v4();
        Self {
            id,
            context: context.membership_identity(),
            association,
            window,
            epoch,
            origin_route,
            consumer: format!("linked-session:{id}"),
            placement,
            owner: Mutex::new(None),
            retired: tokio::sync::watch::channel(false).0,
            web_signals: Default::default(),
        }
    }

    fn matches_window(&self, routes: &RemoteRoutes, bound: Option<&str>, epoch: u64) -> bool {
        !*self.retired.borrow()
            && bound == Some(&origin_binding_id(&self.context, &self.association))
            && same_route(
                routes.window(&self.window).as_ref(),
                self.origin_route.as_ref(),
            )
            && epoch == self.epoch
    }

    fn matches_owner(&self, root: &str, participant: Option<Uuid>) -> bool {
        self.root() == root
            && participant.is_some()
            && self.owner().map(|owner| owner.participant_id) == participant
    }

    fn linked_member(&self, catalog: &MachineCatalog) -> bool {
        let a = &self.association;
        catalog
            .linked_member(
                &self.context,
                a.group_id,
                &a.origin,
                &a.target,
                a.origin_admission,
                a.target_admission,
            )
            .is_ok()
    }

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

    pub(super) fn legacy_host(&self) -> Option<&Arc<RuntimeHost>> {
        self.context.legacy()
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
                            && app.state::<RemoteRoutes>().linked.current(&app,&lease)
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
    host: &impl CopyFacts,
    window: &str,
    association: &Association,
) -> bool {
    let id = origin_binding_id(host, association);
    app.state::<AppWindowState>()
        .bound_project_id(window)
        .as_deref()
        == Some(&id)
}

fn origin_binding_id(host: &impl CopyFacts, association: &Association) -> String {
    if association.origin.machine_id == host.machine_id() {
        association.origin.project_id.clone()
    } else {
        crate::runtime::copy_address::project_key(&association.origin)
    }
}

fn associate(
    app: &AppHandle,
    host: &impl CopyFacts,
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
fn same_origin_route(app: &AppHandle, window: &str, expected: Option<&Arc<RemoteProject>>) -> bool {
    let current = app.state::<RemoteRoutes>().window(window);
    same_route(current.as_ref(), expected)
}

fn same_route(current: Option<&Arc<RemoteProject>>, expected: Option<&Arc<RemoteProject>>) -> bool {
    match (current, expected) {
        (Some(current), Some(expected)) => Arc::ptr_eq(current, expected),
        (None, None) => true,
        _ => false,
    }
}

async fn artifact_available(app: &AppHandle, lease: &Lease) -> bool {
    if let Some(route) = &lease.origin_route {
        if route.address != lease.association.origin
            || route.can_connect().is_err()
            || !same_origin_route(app, &lease.window, Some(route))
        {
            return false;
        }
        return route
            .state
            .lock()
            .await
            .client
            .as_ref()
            .is_some_and(|client| !client.is_closed());
    }
    // No prepared route is ever replaced by a disk read. Only the legacy
    // embedded window has this compatibility admission until cutover.
    lease.context.legacy().is_some_and(|host| {
        lease.association.origin.machine_id == host.identity().machine.id
            && host
                .resolve_project(&lease.association.origin)
                .is_ok_and(|entry| {
                    Path::new(&entry.path).is_dir()
                        && !app.state::<RemoteRoutes>().separate(Path::new(&entry.path))
                })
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
        window: &str,
        id: Uuid,
        root: &str,
    ) -> Result<Arc<Lease>, RuntimeError> {
        let lease = self.get(window, id)?;
        if lease.root() != root
            || lease.owner().is_none()
            || !self.current(app, &lease)
            || !artifact_available(app, &lease).await
            || !self.current(app, &lease)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(lease)
    }

    pub(super) fn source_current(
        &self,
        app: &AppHandle,
        lease: &Lease,
        owner: svode_runtime::agent_sessions::CatalogOwner,
    ) -> bool {
        self.current(app, lease) && lease.owner() == Some(owner)
    }

    /// Serialize device publication with exact lease and membership retirement.
    pub(super) fn with_current_source<T>(
        &self,
        app: &AppHandle,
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
            || !origin_bound(app, &lease.context, &lease.window, &lease.association)
            || !same_origin_route(app, &lease.window, lease.origin_route.as_ref())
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
        if !same_origin_route(app, &lease.window, lease.origin_route.as_ref()) {
            return Err(RuntimeError::AddressDenied);
        }
        routes.publish_content_export(&lease.window, artifacts.as_deref(), || {
            app.state::<AppWindowState>().with_bound_project(
                &lease.window,
                &origin_binding_id(&lease.context, association),
                || {
                    app.state::<MachineCatalog>().with_linked_member(
                        &lease.context,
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
        window: &str,
        id: Uuid,
        root: &str,
        expected_participant: Option<Uuid>,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let lease = self.get(window, id)?;
        if !self.current(app, &lease) || !lease.matches_owner(root, expected_participant) {
            return Err(RuntimeError::AddressDenied);
        }
        if !artifact_available(app, &lease).await || !self.current(app, &lease) {
            return Err(RuntimeError::AddressDenied);
        }
        lease.remote().cloned().ok_or(RuntimeError::AddressDenied)
    }

    pub(super) fn remote_current(
        &self,
        app: &AppHandle,
        window: &str,
        id: Uuid,
        route: &Arc<RemoteProject>,
    ) -> bool {
        self.get(window, id).is_ok_and(|lease| {
            self.current(app, &lease)
                && lease
                    .remote()
                    .is_some_and(|current| Arc::ptr_eq(current, route))
        })
    }

    fn current(&self, app: &AppHandle, lease: &Lease) -> bool {
        !*lease.retired.borrow()
            && self
                .0
                .lock()
                .unwrap()
                .get(&lease.id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), lease))
            && lease.matches_window(
                &app.state::<RemoteRoutes>(),
                app.state::<AppWindowState>()
                    .bound_project_id(&lease.window)
                    .as_deref(),
                app.state::<svode_runtime::content_source::ContentSourceState>()
                    .epoch(&lease.window),
            )
            && lease.linked_member(&app.state::<MachineCatalog>())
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

    pub(crate) fn retire_unlinked(&self, app: &AppHandle) {
        self.retire(app, |lease| {
            associate(app, &lease.context, &lease.association).is_err()
        });
    }

    pub(crate) fn local_consumer_current(
        &self,
        app: &AppHandle,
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
                && self.current(app, &lease)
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
        context: &CopyContext,
        window: &str,
        epoch: u64,
        association: &Association,
        activate: bool,
    ) -> Result<Arc<Lease>, RuntimeError> {
        associate(app, context, association)?;
        if app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window)
            != epoch
        {
            return Err(RuntimeError::RuntimeRestarted);
        }
        if association.origin == association.target {
            return Err(RuntimeError::AddressDenied);
        }
        if !origin_bound(app, context, window, association) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        let origin_route = app.state::<RemoteRoutes>().window(window);
        if origin_route
            .as_ref()
            .is_some_and(|route| route.address != association.origin)
        {
            return Err(RuntimeError::RuntimeRestarted);
        }
        if context.legacy().is_none() && origin_route.is_none() {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        self.retire(app, |lease| {
            lease.window == window
                && (lease.epoch != epoch
                    || !same_origin_route(app, window, lease.origin_route.as_ref()))
        });
        let existing = self
            .0
            .lock()
            .unwrap()
            .values()
            .find(|lease| {
                lease.window == window && lease.epoch == epoch && &lease.association == association
            })
            .cloned();
        if let Some(lease) = existing {
            let needs_admission = activate
                && lease.remote().is_some_and(|route| {
                    route.is_prepared_local()
                        && route.state.try_lock().is_ok_and(|state| {
                            state
                                .client
                                .as_ref()
                                .is_none_or(|client| client.is_closed())
                        })
                });
            if !needs_admission {
                return Ok(lease);
            }
            self.retire(app, |current| current.id == lease.id);
        }
        if let Some(route) = &origin_route {
            if route.can_connect().is_err()
                || route
                    .state
                    .lock()
                    .await
                    .client
                    .as_ref()
                    .is_none_or(|client| client.is_closed())
            {
                return Err(RuntimeError::RemoteConnectionUnavailable);
            }
        }
        if app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window)
            != epoch
            || !same_origin_route(app, window, origin_route.as_ref())
            || associate(app, context, association).is_err()
        {
            return Err(RuntimeError::RuntimeRestarted);
        }
        let placement = placement(app, context, association, false, activate).await?;
        let lease = Arc::new(Lease::new(
            context.clone(),
            association.clone(),
            window.to_owned(),
            epoch,
            origin_route.clone(),
            placement,
        ));
        let id = lease.id;
        let mut leases = self.0.lock().unwrap();
        if associate(app, context, association).is_err()
            || !origin_bound(app, context, window, association)
            || !same_origin_route(app, window, origin_route.as_ref())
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

pub(in crate::runtime) async fn saved_remote_route(
    app: &AppHandle,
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
            crate::ssh::linked_session_connector(
                app.clone(),
                crate::ssh::machines::device(app)
                    .await
                    .map_err(|_| RuntimeError::AddressDenied)?,
                address.machine_id,
            ),
        ),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(in crate::runtime) async fn saved_local_route(
    app: &AppHandle,
    path: &str,
) -> Result<Arc<RemoteProject>, RuntimeError> {
    let context = CopyContext::read(app)
        .await
        .map_err(|_| RuntimeError::AddressDenied)?;
    let record = context.local_path(path)?;
    app.state::<RemoteRoutes>()
        .linked_local_route(&record, true, false)
        .await
}

async fn placement(
    app: &AppHandle,
    context: &CopyContext,
    association: &Association,
    passive: bool,
    _activate: bool,
) -> Result<Placement, RuntimeError> {
    if association.target.machine_id != context.machine_id() {
        let key = crate::runtime::copy_address::project_key(&association.target);
        return Ok(Placement::Remote(saved_remote_route(app, &key).await?));
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if context.legacy().is_none() {
        let record = context.local_record(&association.target)?;
        return Ok(Placement::Remote(
            app.state::<RemoteRoutes>()
                .linked_local_route(&record, passive, _activate)
                .await?,
        ));
    }
    let host = context
        .legacy()
        .ok_or(RuntimeError::CapabilityUnavailable)?;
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
    lease: &Lease,
    operation: &str,
    params: Value,
    stream: Option<Stream>,
) -> Result<Value, RuntimeError> {
    let mut retired = lease.retired.subscribe();
    tokio::select! {biased;_=retired.wait_for(|retired|*retired)=>Err(RuntimeError::RuntimeRestarted),result=dispatch_call(app,lease,operation,params,stream)=>result}
}

async fn dispatch_call(
    app: &AppHandle,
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
            let host = lease.context.legacy().ok_or(RuntimeError::AddressDenied)?;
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

pub(in crate::runtime) fn read_only_session_snapshot(mut result: Value) -> Value {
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
                if !linked.current(app, &lease) {
                    return Err(RuntimeError::AddressDenied);
                }
                if requires_active_artifacts(&operation) && !artifact_available(app, &lease).await {
                    return Err(RuntimeError::RemoteConnectionUnavailable);
                }
                if !linked.current(app, &lease) {
                    return Err(RuntimeError::AddressDenied);
                }
                let stream = stream.map(|stream| {
                    let retired = lease.retired.subscribe();
                    let app = app.clone();
                    let lease = lease.clone();
                    Stream::new(move |json| {
                        !*retired.borrow()
                            && app.state::<RemoteRoutes>().linked.current(&app, &lease)
                            && serde_json::from_str::<Value>(&json)
                                .is_ok_and(|value| stream.send(value))
                    })
                });
                let result = dispatch(app, &lease, &operation, params, stream).await;
                if !linked.current(app, &lease) {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                result
            }
            Self::Source {
                association,
                passive,
                force,
                activate,
            } => {
                let host = CopyContext::read(app)
                    .await
                    .map_err(|_| RuntimeError::AddressDenied)?;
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
                    let placement = placement(app, &host, &association, true, false).await;
                    placement.map(|placement| {
                        Arc::new(Lease {
                            id: Uuid::new_v4(),
                            consumer: format!("saved-session:{}", Uuid::new_v4()),
                            window: window.to_owned(),
                            epoch,
                            origin_route: None,
                            context: host.membership_identity(),
                            association: association.clone(),
                            placement,
                            owner: Mutex::new(None),
                            retired: tokio::sync::watch::channel(false).0,
                            web_signals: Default::default(),
                        })
                    })
                } else {
                    linked
                        .acquire(app, &host, window, epoch, &association, activate)
                        .await
                };
                let epoch_current = || {
                    app.state::<svode_runtime::content_source::ContentSourceState>()
                        .epoch(window)
                        == epoch
                };
                let result = async {
                    let lease = lease.as_ref().map_err(Clone::clone)?;
                    let require_current = || {
                        if !epoch_current() || (!passive && !linked.current(app, lease)) {
                            return Err(RuntimeError::RuntimeRestarted);
                        }
                        associate(app, &host, &association)
                    };
                    require_current()?;
                    // Capture the actual channel before the first response.
                    // A list from an old generation cannot be paired with
                    // Spaces (or a new source owner) after reconnect.
                    let channel = match lease.remote() {
                        Some(remote) => Some(remote.connect(None).await?),
                        None => None,
                    };
                    require_current()?;
                    let operation = if passive {
                        "agent_sessions_list_saved"
                    } else if force {
                        "agent_sessions_refresh"
                    } else {
                        "agent_sessions_list"
                    };
                    let list = dispatch(
                        app,
                        lease,
                        operation,
                        json!({"projectPath": lease.root()}),
                        None,
                    )
                    .await?;
                    require_current()?;
                    let owner: svode_runtime::agent_sessions::CatalogOwner =
                        super::decode(list["owner"].clone())?;
                    if owner.machine_id != association.target.machine_id
                        || (owner.machine_id == host.machine_id()
                            && owner.participant_id != host.participant())
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    let spaces = if passive {
                        Value::Null
                    } else {
                        dispatch(
                            app,
                            lease,
                            "list_spaces",
                            json!({"spacePath": lease.root()}),
                            None,
                        )
                        .await?
                    };
                    let (generation, instance, capabilities) =
                        if let (Some(remote), Some(channel)) = (lease.remote(), channel.as_ref()) {
                            let state = remote.state.lock().await;
                            remote.require_client(&state, channel)?;
                            let hello = channel.hello();
                            if channel.is_closed()
                                || remote.agent_owner(channel) != owner
                                || (list["terminalInstanceId"].is_string()
                                    && list["terminalInstanceId"] != json!(hello.instance_id))
                            {
                                return Err(RuntimeError::RuntimeRestarted);
                            }
                            (
                                state.generation,
                                hello.instance_id,
                                hello.capabilities.clone(),
                            )
                        } else {
                            (
                                0,
                                host.legacy()
                                    .ok_or(RuntimeError::AddressDenied)?
                                    .identity()
                                    .instance_id,
                                CAPABILITIES.to_vec(),
                            )
                        };
                    require_current()?;
                    if snapshot.as_ref().is_some_and(|prior| prior.owner != owner) {
                        catalog
                            .retire_session_snapshot(
                                &host,
                                association.group_id,
                                &association.origin,
                                &association.target,
                                association.origin_admission,
                                association.target_admission,
                                Some(owner),
                            )
                            .map_err(|_| RuntimeError::AddressDenied)?;
                        snapshot = None;
                    }
                    *lease.owner.lock().unwrap() = Some(owner);
                    if complete(&list) {
                        catalog
                            .save_session_snapshot(
                                &host,
                                association.group_id,
                                &association.origin,
                                SessionSnapshot {
                                    address: association.target.clone(),
                                    owner,
                                    result: read_only_session_snapshot(list.clone()),
                                },
                                association.origin_admission,
                                association.target_admission,
                            )
                            .map_err(|_| RuntimeError::AddressDenied)?;
                    }
                    require_current()?;
                    let previous = snapshot
                        .as_ref()
                        .filter(|prior| prior.owner == owner)
                        .map(|prior| &prior.result);
                    let host_native_open = !passive
                        && capabilities.contains(&Capability::ContentSource)
                        && lease
                            .remote()
                            .is_some_and(|route| route.is_prepared_local());
                    Ok::<_, RuntimeError>(json!({
                        "hostNativeOpen": host_native_open,
                        "lease": if passive { None } else { Some(lease.id) },
                        "projectPath": lease.root(),
                        "list": if passive { read_only_session_snapshot(list) } else { list },
                        "spaces": spaces,
                        "snapshot": previous,
                        "capabilities": capabilities,
                        "generation": generation,
                        "instanceId": instance,
                        "available": true
                    }))
                }
                .await;
                if passive && let Ok(lease) = &lease {
                    lease.close(app);
                }
                if !epoch_current() {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                associate(app, &host, &association)?;
                match result {
                    Ok(result) => Ok(result),
                    Err(error) => {
                        if !passive
                            && lease
                                .as_ref()
                                .is_ok_and(|lease| !linked.current(app, lease))
                        {
                            return Err(RuntimeError::RuntimeRestarted);
                        }
                        let denied = matches!(error, RuntimeError::AddressDenied);
                        // A local registered copy may not have a store yet.
                        // Preserve its exact passive catalogue as inert metadata
                        // without opening it during a mounted/periodic read.
                        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                        if !passive
                            && !denied
                            && host.legacy().is_none()
                            && association.target.machine_id == host.machine_id()
                            && let Ok(record) = host.local_record(&association.target)
                            && let Ok(route) = routes.linked_local_route(&record, true, false).await
                        {
                            let read = route
                                .call(
                                    "agent_sessions_list_saved",
                                    json!({"projectPath":route.root_key()}),
                                    None,
                                )
                                .await;
                            route.close();
                            if !epoch_current() {
                                return Err(RuntimeError::RuntimeRestarted);
                            }
                            associate(app, &host, &association)?;
                            if let Ok(list) = read
                                && let Ok(owner) =
                                    super::decode::<svode_runtime::agent_sessions::CatalogOwner>(
                                        list["owner"].clone(),
                                    )
                                && owner.machine_id == association.target.machine_id
                                && owner.participant_id == host.participant()
                            {
                                if snapshot.as_ref().is_some_and(|prior| prior.owner != owner) {
                                    catalog
                                        .retire_session_snapshot(
                                            &host,
                                            association.group_id,
                                            &association.origin,
                                            &association.target,
                                            association.origin_admission,
                                            association.target_admission,
                                            Some(owner),
                                        )
                                        .map_err(|_| RuntimeError::AddressDenied)?;
                                    snapshot = None;
                                }
                                if complete(&list) {
                                    catalog
                                        .save_session_snapshot(
                                            &host,
                                            association.group_id,
                                            &association.origin,
                                            SessionSnapshot {
                                                address: association.target.clone(),
                                                owner,
                                                result: read_only_session_snapshot(list.clone()),
                                            },
                                            association.origin_admission,
                                            association.target_admission,
                                        )
                                        .map_err(|_| RuntimeError::AddressDenied)?;
                                }
                                if snapshot.as_ref().is_none_or(|prior| prior.owner != owner)
                                    || complete(&list)
                                {
                                    snapshot = Some(SessionSnapshot {
                                        address: association.target.clone(),
                                        owner,
                                        result: read_only_session_snapshot(list),
                                    });
                                }
                            }
                        }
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
    host: &impl CopyFacts,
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
        if !routes.linked.current(app, &lease) {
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
    host: &impl CopyFacts,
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
    let host = CopyContext::read(app)
        .await
        .map_err(|_| RuntimeError::AddressDenied)?;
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
        if let Some(route) = app
            .state::<RemoteRoutes>()
            .window(window)
            .filter(|route| route.is_prepared_local() && route.root_key() == path)
        {
            route.address.clone()
        } else {
            host.local_path(path)?.address
        }
    };
    let own_local = (origin.machine_id == host.machine_id()).then_some(host.participant());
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

#[cfg(test)]
pub(super) fn fixture_lease(
    context: CopyContext,
    group: &crate::ssh::catalog::copies::CopyGroupView,
    origin: Arc<RemoteProject>,
    target: Arc<RemoteProject>,
    owner: svode_runtime::agent_sessions::CatalogOwner,
) -> Lease {
    let association = Association {
        group_id: group.id,
        origin: origin.address.clone(),
        target: target.address.clone(),
        origin_admission: group.admission(&origin.address),
        target_admission: group.admission(&target.address),
    };
    let lease = Lease::new(
        context,
        association,
        "window".into(),
        42,
        Some(origin),
        Placement::Remote(target),
    );
    *lease.owner.lock().unwrap() = Some(owner);
    lease
}
#[cfg(test)]
impl Lease {
    pub(super) fn fixture_source(
        &self,
        catalog: &MachineCatalog,
        routes: &RemoteRoutes,
        bound: Option<&str>,
        epoch: u64,
        root: &str,
        participant: Option<Uuid>,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        if !self.matches_window(routes, bound, epoch)
            || !self.linked_member(catalog)
            || !self.matches_owner(root, participant)
        {
            return Err(RuntimeError::AddressDenied);
        }
        self.remote().cloned().ok_or(RuntimeError::AddressDenied)
    }
}

/// Exercise the real membership and durable owner proof without a Desktop
/// window. Only tests may construct an admission this way.
#[cfg(test)]
pub(super) fn admit_navigation_fixture(
    catalog: Arc<MachineCatalog>,
    host: impl CopyFacts + Send + Sync + 'static,
    origin: ProjectAddress,
    operation: &str,
    params: &Value,
) -> Result<NavigationAdmission, RuntimeError> {
    let (references, clean) = collect_navigation_references(params)?;
    let own_local = (origin.machine_id == host.machine_id()).then_some(host.participant());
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
    origin_route: Option<Arc<RemoteProject>>,
    context: CopyContext,
    epoch: u64,
}
pub(in crate::runtime) async fn admit_active_snapshot(
    app: &AppHandle,
    window: &str,
    params: &Value,
    epoch: u64,
) -> Option<ActiveSnapshotProof> {
    let id = app.state::<AppWindowState>().bound_project_id(window)?;
    let route = app.state::<RemoteRoutes>().window(window);
    let host = CopyContext::read(app).await.ok()?;
    let project_path = params["projectPath"].as_str()?.to_owned();
    let address = if let Some(route) = &route {
        if route.root_key() != project_path {
            return None;
        }
        route.address.clone()
    } else {
        let record = host.local_path(&project_path).ok()?;
        if record.address.project_id != id {
            return None;
        }
        record.address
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
        || !same_origin_route(app, window, route.as_ref())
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
        origin_route: route,
        context: host,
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
    let host = &proof.context;
    let association = &proof.association;
    if !origin_bound(app, host, window, association)
        || associate(app, host, association).is_err()
        || app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window)
            != proof.epoch
        || !same_origin_route(app, window, proof.origin_route.as_ref())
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
                host,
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
                host,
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
        host,
        association.group_id,
        &association.origin,
        SessionSnapshot {
            address: association.target.clone(),
            owner,
            result: read_only_session_snapshot(result.clone()),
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
        let snapshot = read_only_session_snapshot(value);
        let row = &snapshot["sessions"][0];
        assert_eq!(row["status"]["state"], "waiting");
        assert_eq!(row["sourceHadTerminal"], true);
        assert!(row["runtime"]["ptyId"].is_null());
        assert!(row["resumeCommand"].is_null());
        assert!(snapshot["pendingTerminals"].is_null());
    }
}
