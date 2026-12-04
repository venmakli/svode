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
}

impl Lease {
    fn root(&self) -> String {
        match &self.placement {
            Placement::Remote(route) => route.root_key(),
            Placement::Embedded { root, .. } => root.to_string_lossy().into_owned(),
        }
    }

    fn remote(&self) -> Option<&Arc<RemoteProject>> {
        match &self.placement {
            Placement::Remote(route) => Some(route),
            _ => None,
        }
    }

    fn close(&self, app: &AppHandle) {
        self.retired.send_replace(true);
        match &self.placement {
            Placement::Remote(route) => route.close(),
            Placement::Embedded { .. } => {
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
    let id = if association.origin.machine_id == host.identity().machine.id {
        association.origin.project_id.clone()
    } else {
        crate::runtime::copy_address::project_key(&association.origin)
    };
    app.state::<AppWindowState>()
        .bound_project_id(window)
        .as_deref()
        == Some(&id)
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
    }

    pub(crate) fn retire_unlinked(&self, app: &AppHandle, host: &RuntimeHost) {
        self.retire(app, |lease| {
            associate(app, host, &lease.association).is_err()
        });
    }

    pub(crate) fn local_terminal_current(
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

/// Navigation lives at the artifact copy, even when a reference points to
/// a different machine. Only this narrow key field can carry a foreign
/// address; neither the reference nor the group is authority to act on it.
pub(in crate::runtime) async fn validate_navigation(
    app: &AppHandle,
    window: &str,
    operation: &str,
    params: &Value,
) -> Result<bool, RuntimeError> {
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
        return Ok(false);
    }
    let mut clean = params.clone();
    let mut keys = Vec::new();
    fn collect(
        key: &mut Value,
        keys: &mut Vec<(ProjectAddress, Uuid)>,
    ) -> Result<(), RuntimeError> {
        let (kind, field) = match key["kind"].as_str() {
            Some("session") => ("catalog-session", "sessionId"),
            Some("sessionLaunch") => ("session-launch", "launchId"),
            _ => return Ok(()),
        };
        if let Some(id) = key[field]
            .as_str()
            .filter(|id| crate::runtime::copy_address::is_remote_key(id))
        {
            keys.push(
                crate::runtime::copy_address::navigation_session_ref(id, kind)
                    .ok_or(RuntimeError::AddressDenied)?,
            );
            key[field] = json!("session-reference");
        }
        Ok(())
    }
    if let Some(item) = clean.get_mut("item") {
        collect(&mut item["key"], &mut keys)?;
    }
    if let Some(before) = clean.get_mut("before") {
        collect(before, &mut keys)?;
    }
    if let Some(array) = clean.get_mut("keys").and_then(Value::as_array_mut) {
        for key in array {
            collect(key, &mut keys)?;
        }
    }
    if keys.is_empty() {
        return Ok(false);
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
    let copies = catalog
        .project_copies(&host)
        .map_err(|_| RuntimeError::AddressDenied)?;
    let group = copies
        .groups
        .iter()
        .find(|group| group.members.contains(&origin));
    for (address, participant) in keys {
        if address == origin {
            continue;
        } // The ordinary projection checks its own participant.
        if matches!(
            operation,
            "navigation_unpin" | "navigation_unkeep" | "navigation_forget"
        ) {
            continue;
        } // Removing a precise inert reference cannot operate on the source.
        let group = group
            .filter(|group| group.members.contains(&address))
            .ok_or(RuntimeError::AddressDenied)?;
        let owner = svode_runtime::agent_sessions::CatalogOwner {
            machine_id: address.machine_id,
            participant_id: participant,
        };
        let routes = app.state::<RemoteRoutes>();
        let live = routes.linked.0.lock().unwrap().values().any(|lease| {
            lease.window == window
                && lease.association.origin == origin
                && lease.association.target == address
                && lease.association.group_id == group.id
                && lease.association.origin_admission == group.admission(&origin)
                && lease.association.target_admission == group.admission(&address)
                && *lease.owner.lock().unwrap() == Some(owner)
        });
        let stored = catalog
            .session_snapshot(
                &host,
                group.id,
                &origin,
                &address,
                group.admission(&origin),
                group.admission(&address),
            )
            .map_err(|_| RuntimeError::AddressDenied)?
            .is_some_and(|snapshot| snapshot.owner == owner);
        if !live && !stored {
            return Err(RuntimeError::AddressDenied);
        }
    }
    // Permit the local dispatch only if no other remote-shaped argument is
    // hidden in the request. ProjectPath itself is still routed normally.
    Ok(!crate::runtime::copy_address::has_remote_path_argument(
        &clean,
    ))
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
