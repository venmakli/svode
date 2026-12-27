//! A project window that uses this installation's separately served runtime.

use std::collections::HashMap;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use svode_agents::identity::SessionKey;
use svode_protocol::{
    Capability, ProjectAddress, RequestAddress, RuntimeError, routing::OperationRouting,
};
use svode_runtime::Address;
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::local::control::LocalControl;
use svode_runtime::projects::SpaceInfo;
use svode_runtime::signals::SignalScope;
use tauri::Manager;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::AppError;

use super::copy_address::{is_remote_key, project_key, space_key};
use copy::CopySource;

mod activity;
mod agent_projection;
pub(crate) mod app_view;
mod client;
pub(crate) mod config_repair;
mod content_export;
pub(crate) mod copy;
mod git_projection;
mod git_transfers;
mod import;
pub(crate) mod linked_sessions;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod local;
pub(crate) mod native_intents;
mod navigation_projection;
pub(super) mod session_attachments;
pub(crate) mod session_content;
mod signals;
pub(crate) mod status;
mod terminal;

use status::{ConnectionPhase, ConnectionState};
use svode_client::recovery::Access;

pub(crate) struct RemoteRoutes(Arc<RemoteRoutesState>);

// The Home relay can weakly reference the same route registry for recovery
// without keeping the Desktop's connections alive after their owner drops.
impl std::ops::Deref for RemoteRoutes {
    type Target = RemoteRoutesState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub(crate) struct RemoteRoutesState {
    pub(crate) linked: linked_sessions::LinkedSessions,
    pub(crate) session_content: session_content::SessionContentRoutes,
    windows: Mutex<HashMap<String, Arc<RemoteProject>>>,
    copies: Mutex<HashMap<String, CopySource>>,
    copy_attempts: Mutex<HashMap<String, u64>>,
    // Explicit local disconnect/removal blocks all saved-copy join attempts,
    // including passive Home reads, until authenticated user reconnection.
    suspended_machines: Mutex<HashMap<uuid::Uuid, ConnectionPhase>>,
    local_control: Arc<LocalControl>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_home: tokio::sync::Mutex<Option<local::home::LocalHomeConnection>>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_home_startup: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_start_failure: Mutex<Option<RuntimeError>>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    sign_in_views: Mutex<HashMap<uuid::Uuid, local::sign_in::SignInView>>,
    // A degraded selection is a window's exact source evidence, never an
    // operational project route. Only an explicit registered recheck can
    // replace it with a hydrated route.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_degraded: Mutex<HashMap<String, local::DegradedSelection>>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_executable: Option<PathBuf>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    local_view_writes: tokio::sync::Mutex<()>,
    client_exiting: std::sync::atomic::AtomicBool,
}

impl RemoteRoutes {
    fn machine_routes(&self) -> Vec<Arc<RemoteProject>> {
        let mut routes: Vec<_> = self.windows.lock().unwrap().values().cloned().collect();
        routes.extend(self.linked.remotes());
        routes
    }

    pub(crate) fn machine_phase(&self, machine: uuid::Uuid) -> Option<ConnectionPhase> {
        self.suspended_machines
            .lock()
            .unwrap()
            .get(&machine)
            .copied()
    }

    pub(crate) fn machine_channel(&self, machine: uuid::Uuid) -> Option<Arc<ChannelClient>> {
        self.machine_routes()
            .into_iter()
            .filter(|route| {
                route.is_external()
                    && route.address.machine_id == machine
                    && route.access.borrow().check().is_ok()
            })
            .find_map(|route| {
                let state = route.state.try_lock().ok()?;
                if !state.session.current_access(&route.access.borrow()) {
                    return None;
                }
                state
                    .client
                    .as_ref()
                    .filter(|client| !client.is_closed())
                    .cloned()
            })
    }

    pub(crate) fn machine_has_routes(&self, machine: uuid::Uuid) -> bool {
        self.machine_routes().iter().any(|route| {
            route.address.machine_id == machine
                && route.is_external()
                && route.access.borrow().check().is_ok()
        })
    }

    pub(crate) fn resume_machine(&self, machine: uuid::Uuid) {
        let mut suspended = self.suspended_machines.lock().unwrap();
        suspended.remove(&machine);
        for route in self
            .machine_routes()
            .iter()
            .filter(|route| route.is_external() && route.address.machine_id == machine)
        {
            if route.access.send_if_modified(Access::resume) {
                route.reconnect_wake.notify_one();
            }
        }
    }

    pub(crate) fn suspend_machine(&self, machine: uuid::Uuid, phase: ConnectionPhase) {
        let mut suspended = self.suspended_machines.lock().unwrap();
        suspended.insert(machine, phase);
        if phase == ConnectionPhase::MachineRemoved {
            self.copies
                .lock()
                .unwrap()
                .retain(|_, copy| copy.address.machine_id != machine);
        }
        for route in self
            .machine_routes()
            .iter()
            .filter(|route| route.is_external() && route.address.machine_id == machine)
        {
            route.pause(phase);
        }
    }

    fn with_machine_active<T>(
        &self,
        machine: uuid::Uuid,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let suspended = self.suspended_machines.lock().unwrap();
        if suspended.contains_key(&machine) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        action()
    }

    pub(crate) fn window(&self, label: &str) -> Option<Arc<RemoteProject>> {
        self.windows.lock().unwrap().get(label).cloned()
    }

    pub(super) fn admit_copy_session(
        &self,
        window: &str,
        session: u64,
    ) -> Result<(), RuntimeError> {
        if self.window(window).and_then(|route| route.copy_session()) != Some(session) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        Ok(())
    }

    pub(super) fn route_call(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
    ) -> Result<Option<Arc<RemoteProject>>, RuntimeError> {
        svode_runtime::route_operation(operation, params, |address, routing| {
            // These host-addressed wire calls are connection-owned window
            // resources, not independent installation-level actions. Their
            // exact route owns the catalogue/draft/stream or issued Skill
            // handle; the server proves the object on that channel.
            if matches!(address, Address::Host)
                && matches!(
                    operation,
                    "agent_runtime_subscribe"
                        | "agent_runtime_unsubscribe"
                        | "agent_runtime_release_draft"
                        | "agent_sessions_hold_catalog"
                        | "agent_sessions_raise_catalog"
                        | "agent_sessions_release_catalog"
                        | "agent_context_list_skill_files"
                        | "agent_context_read_skill_file"
                        | "agent_actors_generate_id"
                )
            {
                return self
                    .window(window)
                    .filter(|route| route.matches(&address, routing))
                    .map(Some)
                    .ok_or(RuntimeError::AddressDenied);
            }
            self.for_call(window, &address, routing)
        })?
    }

    /// Home Search may read a different registered local project without
    /// changing the window's selected source. Only these existing operations
    /// can request a detached route; keep normal and degraded selections on
    /// their exact existing admission paths.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn saved_local_search_path(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
        copy_session: Option<u64>,
    ) -> Result<Option<String>, RuntimeError> {
        if copy_session.is_some()
            || !svode_runtime::project_open::registered_search_operation(operation)
        {
            return Ok(None);
        }
        svode_runtime::route_operation(operation, params, |address, routing| {
            let Address::Project(path) = address else {
                return Err(RuntimeError::AddressDenied);
            };
            if is_remote_key(path)
                || self
                    .window(window)
                    .is_some_and(|route| route.matches(&address, routing))
            {
                return Ok(None);
            }
            if let Some(error) = self
                .local_degraded
                .lock()
                .unwrap()
                .get(window)
                .and_then(|source| source.data_error(&address, routing.capability))
            {
                return Err(error);
            }
            Ok(Some(path.to_owned()))
        })?
    }

    pub(super) fn for_call(
        &self,
        window: &str,
        address: &Address<'_>,
        operation: OperationRouting,
    ) -> Result<Option<Arc<RemoteProject>>, RuntimeError> {
        let routes = self.windows.lock().unwrap();
        let bound = routes.get(window);
        // Host intent cannot be inferred from the active window (which
        // may be an SSH copy). Use the explicit host route instead.
        if matches!(address, Address::Host)
            && operation.scope != svode_protocol::routing::Scope::Project
        {
            return Err(RuntimeError::AddressDenied);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if bound.is_none()
            && let Some(error) = self
                .local_degraded
                .lock()
                .unwrap()
                .get(window)
                .and_then(|source| source.data_error(address, operation.capability))
        {
            return Err(error);
        }
        bound
            .filter(|remote| remote.matches(address, operation))
            .cloned()
            .map(Some)
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(crate) fn current(&self, label: &str, remote: &RemoteProject) -> bool {
        let windows = self.windows.lock().unwrap();
        windows
            .get(label)
            .is_some_and(|route| std::ptr::eq(route.as_ref(), remote))
    }

    pub(crate) fn publish_content_export<T>(
        &self,
        label: &str,
        remote: Option<&RemoteProject>,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let windows = self.windows.lock().unwrap();
        match (windows.get(label), remote) {
            (Some(current), Some(expected)) if std::ptr::eq(current.as_ref(), expected) => {
                expected.live()?
            }
            (None, None) => {}
            _ => return Err(RuntimeError::AddressDenied),
        }
        action()
    }

    pub(super) fn with_current<T>(
        &self,
        label: &str,
        remote: &RemoteProject,
        deliver: impl FnOnce() -> T,
    ) -> Option<T> {
        let windows = self.windows.lock().unwrap();
        // Signal and stream delivery are synchronous; the window cannot
        // retarget between this source check and handing off the frame.
        (windows
            .get(label)
            .is_some_and(|route| std::ptr::eq(route.as_ref(), remote))
            && remote.live().is_ok())
        .then(deliver)
    }

    pub(crate) fn bind(&self, label: &str, remote: Arc<RemoteProject>) {
        let mut windows = self.windows.lock().unwrap();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        self.local_degraded.lock().unwrap().remove(label);
        if let Some(previous) = windows.insert(label.into(), remote) {
            previous.close();
        }
    }

    pub(crate) fn detach_window(&self, label: &str) {
        self.cancel_copy_opening(label);
        if let Some(route) = self.windows.lock().unwrap().remove(label) {
            route.close();
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        self.local_degraded.lock().unwrap().remove(label);
    }

    pub(crate) fn begin_client_exit(&self) {
        self.client_exiting
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempts = self.copy_attempts.lock().unwrap();
        attempts.clear();
        let windows = std::mem::take(&mut *self.windows.lock().unwrap());
        for route in windows.into_values().chain(self.linked.remotes()) {
            route.close();
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            self.local_degraded.lock().unwrap().clear();
            self.sign_in_views.lock().unwrap().clear();
        }
    }

    pub(crate) fn release_project(&self, project_id: &str) -> bool {
        let mut windows = self.windows.lock().unwrap();
        let before = windows.len();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let degraded_removed = {
            let mut degraded = self.local_degraded.lock().unwrap();
            let before = degraded.len();
            degraded.retain(|_, source| source.address.project_id != project_id);
            degraded.len() != before
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let degraded_removed = false;
        windows.retain(|_, remote| {
            let bound_key = if remote.is_external() {
                remote.root.to_str()
            } else {
                Some(remote.address.project_id.as_str())
            };
            if bound_key == Some(project_id) {
                remote.close();
                false
            } else {
                true
            }
        });
        windows.len() != before || degraded_removed
    }
}

pub(crate) fn remote_open_error(error: RuntimeError) -> AppError {
    match error {
        RuntimeError::CapabilityUnavailable => AppError::RuntimeCapabilityUnavailable,
        RuntimeError::AddressDenied => {
            AppError::General("The separate runtime does not own this project".into())
        }
        _ => AppError::General(format!("Separate project runtime unavailable: {error:?}")),
    }
}

#[derive(Default)]
struct Connected {
    metadata_only: bool,
    session: svode_client::session::Session,
    client: Option<Arc<ChannelClient>>,
    watches: HashMap<String, (RequestAddress, bool)>,
    scopes: HashMap<SignalScope, (RequestAddress, Capability)>,
    catalogs: HashMap<u64, u64>,
    drafts: HashMap<u64, u64>,
    activities: HashMap<u64, JoinHandle<()>>,
    git_transfers: HashMap<u64, JoinHandle<()>>,
    terminal_streams: HashMap<String, JoinHandle<()>>,
    sessions: HashMap<SessionKey, String>,
    agent_project_root: Option<String>,
}

impl Connected {
    fn synchronize(&mut self, access: &Access) -> Result<(), RuntimeError> {
        if self.session.synchronize(access)?
            && let Some(client) = self.client.take()
        {
            client.disconnect();
        }
        Ok(())
    }

    fn retire_channel(&mut self) {
        self.session.retire();
        if let Some(client) = self.client.take() {
            client.disconnect();
        }
    }
}

static NEXT_COPY_SESSION: AtomicU64 = AtomicU64::new(1);

enum ProjectPlacement {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Local {
        canonical: PathBuf,
        control: Arc<LocalControl>,
    },
    External {
        session: u64,
        connector: copy::CopyConnector,
    },
}

#[derive(Clone)]
struct ContentBinding {
    client: Arc<ChannelClient>,
    length: u64,
    mime: String,
    playback: bool,
    web: bool,
    session: bool,
    web_parent: Option<(String, u64)>,
    revision: watch::Sender<u64>,
    retired: watch::Sender<bool>,
}

pub(crate) struct RemoteProject {
    /// The same paths that Desktop already issues in project and Space DTOs.
    root: PathBuf,
    address: ProjectAddress,
    placement: ProjectPlacement,
    stopped: watch::Sender<bool>,
    access: watch::Sender<Access>,
    spaces: Mutex<HashMap<String, String>>,
    space_folders: Mutex<HashMap<String, String>>,
    state: AsyncMutex<Connected>,
    connection_state: Mutex<ConnectionState>,
    reconnect_wake: tokio::sync::Notify,
    content_sources: Mutex<HashMap<String, ContentBinding>>,
    session_image_reads: AsyncMutex<()>,
    playback_reads: Arc<tokio::sync::Semaphore>,
    web_reads: Arc<tokio::sync::Semaphore>,
}

impl RemoteProject {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn local(
        root: PathBuf,
        canonical: PathBuf,
        address: ProjectAddress,
        control: Arc<LocalControl>,
    ) -> Self {
        Self {
            address,
            root,
            placement: ProjectPlacement::Local { canonical, control },
            stopped: watch::channel(false).0,
            access: watch::channel(Access::default()).0,
            spaces: Mutex::default(),
            space_folders: Mutex::default(),
            state: AsyncMutex::default(),
            connection_state: Mutex::default(),
            reconnect_wake: tokio::sync::Notify::new(),
            content_sources: Mutex::default(),
            session_image_reads: AsyncMutex::default(),
            playback_reads: Arc::new(tokio::sync::Semaphore::new(1)),
            web_reads: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    fn external(source: CopySource) -> Self {
        Self {
            root: PathBuf::from(project_key(&source.address)),
            address: source.address,
            placement: ProjectPlacement::External {
                session: NEXT_COPY_SESSION.fetch_add(1, Ordering::Relaxed),
                connector: source.connect,
            },
            stopped: watch::channel(false).0,
            access: watch::channel(Access::default()).0,
            spaces: Mutex::default(),
            space_folders: Mutex::default(),
            state: AsyncMutex::default(),
            connection_state: Mutex::default(),
            reconnect_wake: tokio::sync::Notify::new(),
            content_sources: Mutex::default(),
            session_image_reads: AsyncMutex::default(),
            playback_reads: Arc::new(tokio::sync::Semaphore::new(1)),
            web_reads: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// Client-only local routes use the same connection recovery contract as
    /// external copies, without adopting their opaque path/copySession vocabulary.
    pub(in crate::runtime) fn is_prepared_local(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        return matches!(&self.placement, ProjectPlacement::Local { .. });
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        false
    }

    pub(super) fn uses_connection_recovery(&self) -> bool {
        self.is_external() || self.is_prepared_local()
    }

    pub(crate) fn is_external(&self) -> bool {
        self.copy_session().is_some()
    }

    pub(crate) fn copy_session(&self) -> Option<u64> {
        match &self.placement {
            ProjectPlacement::External { session, .. } => Some(*session),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            ProjectPlacement::Local { .. } => None,
        }
    }

    pub(crate) fn root_key(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    /// A page reload retires the renderer's source handles without closing
    /// its project route, other capabilities, or the retained host work.
    pub(crate) fn release_content(&self) {
        let bindings = std::mem::take(&mut *self.content_sources.lock().unwrap());
        for (token, binding) in bindings {
            self.revoke_released_content(token, binding);
        }
    }

    pub(crate) fn release_content_token(&self, token: &str) {
        let retired = {
            let mut sources = self.content_sources.lock().unwrap();
            let mut retired = Vec::new();
            if let Some(binding) = sources.remove(token) {
                let children: Vec<_> = sources
                    .iter()
                    .filter(|(_, item)| {
                        item.web_parent
                            .as_ref()
                            .is_some_and(|(parent, _)| parent == token)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                retired.push((token.to_owned(), binding));
                for child in children {
                    if let Some(binding) = sources.remove(&child) {
                        retired.push((child, binding));
                    }
                }
            }
            retired
        };
        for (token, binding) in retired {
            self.revoke_released_content(token, binding);
        }
    }

    fn revoke_released_content(&self, token: String, binding: ContentBinding) {
        binding.retired.send_replace(true);
        let target = self.project_target();
        tauri::async_runtime::spawn(async move {
            let _ = binding
                .client
                .call(
                    target,
                    "content_source_revoke",
                    serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
                )
                .await;
        });
    }

    fn content_binding_current(
        bindings: &HashMap<String, ContentBinding>,
        binding: &ContentBinding,
    ) -> bool {
        !*binding.retired.borrow()
            && binding
                .web_parent
                .as_ref()
                .is_none_or(|(parent, revision)| {
                    bindings.get(parent).is_some_and(|web| {
                        web.web
                            && web.session
                            && !*web.retired.borrow()
                            && Arc::ptr_eq(&web.client, &binding.client)
                            && *web.revision.borrow() == *revision
                    })
                })
    }

    /// The raw descriptor is requested only on the channel that issued the
    /// session web root, and inherits its exact revision and retirement.
    pub(super) fn session_web_client(
        &self,
        token: &str,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        self.content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|binding| binding.web && binding.session && !*binding.retired.borrow())
            .map(|binding| binding.client.clone())
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(super) async fn session_web_raw(
        &self,
        token: &str,
    ) -> Result<serde_json::Value, RuntimeError> {
        let web = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|binding| binding.web && binding.session)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        self.ensure_content_binding_current(token, &web.client)
            .await?;
        let revision = *web.revision.borrow();
        let value = web
            .client
            .call(
                self.project_target(),
                "content_source_session_web_raw",
                serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
            )
            .await
            .map_err(channel_error)?;
        let raw = value["capabilityToken"]
            .as_str()
            .filter(|raw| raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        let verified = value["format"] == "html"
            && value["sourcePath"].is_null()
            && value["sourceSpaceRelative"].is_null()
            && value["displayName"]
                .as_str()
                .is_some_and(|name| !name.is_empty() && !name.contains(['/', '\\']))
            && value["sizeBytes"].as_u64().is_some();
        let binding = ContentBinding {
            client: web.client.clone(),
            length: value["sizeBytes"].as_u64().unwrap_or_default(),
            mime: "application/octet-stream".into(),
            playback: false,
            web: false,
            session: true,
            web_parent: Some((token.to_owned(), revision)),
            revision: watch::channel(0).0,
            retired: watch::channel(false).0,
        };
        let result = self
            .ensure_content_binding_current(token, &web.client)
            .await;
        let mut sources = self.content_sources.lock().unwrap();
        if result.is_err()
            || !verified
            || !Self::content_binding_current(&sources, &binding)
            || sources.contains_key(&raw)
        {
            drop(sources);
            self.revoke_released_content(raw, binding);
            return Err(RuntimeError::AddressDenied);
        }
        sources.insert(raw, binding);
        Ok(value)
    }

    async fn ensure_content_binding_current(
        &self,
        token: &str,
        client: &Arc<ChannelClient>,
    ) -> Result<(), RuntimeError> {
        self.require_client(&*self.state.lock().await, client)?;
        let sources = self.content_sources.lock().unwrap();
        if !sources.get(token).is_some_and(|binding| {
            Arc::ptr_eq(&binding.client, client) && Self::content_binding_current(&sources, binding)
        }) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    /// A source is delivered only by the exact authenticated channel which
    /// issued it. Never reconnect/replay a capability to another instance.
    pub(crate) async fn read_content(
        &self,
        token: &str,
        head: bool,
        range: Option<&str>,
    ) -> Result<
        (
            String,
            svode_runtime::content_source::range::ReadWindow,
            Vec<u8>,
        ),
        RuntimeError,
    > {
        self.read_bound_content(token, head, range, false).await
    }
    pub(super) async fn read_session_content(
        &self,
        token: &str,
        head: bool,
        range: Option<&str>,
    ) -> Result<
        (
            String,
            svode_runtime::content_source::range::ReadWindow,
            Vec<u8>,
        ),
        RuntimeError,
    > {
        self.read_bound_content(token, head, range, true).await
    }
    async fn read_bound_content(
        &self,
        token: &str,
        head: bool,
        range: Option<&str>,
        session: bool,
    ) -> Result<
        (
            String,
            svode_runtime::content_source::range::ReadWindow,
            Vec<u8>,
        ),
        RuntimeError,
    > {
        use svode_runtime::content_source::range::{RangeFailure, response_window};
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        if binding.web || binding.session != session {
            return Err(RuntimeError::AddressDenied);
        }
        self.require_client(&*self.state.lock().await, &binding.client)?;
        let mut retired = binding.retired.subscribe();
        let read = async {
            let window = response_window(binding.length, head, range, binding.playback);
            // HEAD and range refusals must check the issued generation, not
            // publish stale metadata from the client's binding.
            if head || window.is_err() {
                binding
                    .client
                    .call(
                        self.project_target(),
                        "content_source_validate",
                        serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
                    )
                    .await
                    .map_err(channel_error)?;
                self.ensure_content_binding_current(token, &binding.client)
                    .await?;
            }
            let window = window.map_err(RangeFailure::runtime_error)?;
            if head {
                return Ok((binding.mime.clone(), window, Vec::new()));
            }
            // A browser seek may have multiple outstanding requests, but it
            // cannot fill every shared activity/terminal/Git stream slot
            // with reads from distinct issued playback sources.
            let _permit = if binding.playback {
                Some(
                    self.playback_reads
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| RuntimeError::TransportBusy)?,
                )
            } else {
                None
            };
            let client = &binding.client;
            let open = || async {
                if window.partial {
                    client
                        .open_range_bytes(
                            self.project_target(),
                            Capability::ContentSource,
                            token.into(),
                            window.offset,
                            window.length,
                        )
                        .await
                } else {
                    client
                        .open_bytes(
                            self.project_target(),
                            Capability::ContentSource,
                            token.into(),
                        )
                        .await
                }
                .map_err(channel_error)
            };
            // Git, activity and queue can leave only one stream free. Hold
            // this turn through EOF, including when several tiles mount at once.
            let _image_turn;
            let mut stream = if session && binding.mime.starts_with("image/") {
                use tokio::time::{Duration, Instant, sleep, timeout_at};
                let deadline = Instant::now() + Duration::from_secs(8);
                _image_turn = timeout_at(deadline, self.session_image_reads.lock())
                    .await
                    .map_err(|_| RuntimeError::TransportBusy)?;
                self.ensure_content_binding_current(token, client).await?;
                let mut result = open().await;
                // Peek can still occupy the last slot as the main view opens.
                // Retry only admission on this exact channel and capability.
                let mut delay = Duration::from_millis(50);
                while matches!(result, Err(RuntimeError::TransportBusy)) {
                    result = timeout_at(deadline, async {
                        sleep(delay).await;
                        self.ensure_content_binding_current(token, client).await?;
                        open().await
                    })
                    .await
                    .map_err(|_| RuntimeError::TransportBusy)?;
                    delay = (delay * 2).min(Duration::from_millis(500));
                }
                result?
            } else {
                open().await?
            };
            if stream.length() != Some(window.length)
                || window.length > svode_runtime::content_source::media::FULL_RESPONSE_LIMIT
            {
                return Err(RuntimeError::AddressDenied);
            }
            let mut bytes = Vec::with_capacity(window.length as usize);
            while let Some(chunk) = stream.read().await.map_err(|error| match error {
                ChannelError::StreamClosed(svode_protocol::stream::StreamEnd::SourceFailed) => {
                    svode_runtime::content_source::source_changed_error()
                }
                ChannelError::StreamClosed(svode_protocol::stream::StreamEnd::Cancelled) => {
                    RuntimeError::AddressDenied
                }
                error => channel_error(error),
            })? {
                bytes.extend(chunk);
                if bytes.len() as u64 > window.length {
                    return Err(RuntimeError::AddressDenied);
                }
            }
            self.ensure_content_binding_current(token, client).await?;
            if bytes.len() as u64 != window.length {
                return Err(RuntimeError::AddressDenied);
            }
            Ok((binding.mime.clone(), window, bytes))
        };
        // Dropping the byte stream immediately sends Stop even when its host
        // reader is waiting on credit. Do not depend on a delayed revoke RPC.
        let result = tokio::select! {
            biased;
            _ = retired.wait_for(|value| *value) => Err(RuntimeError::AddressDenied),
            result = read => result,
        };
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        result
    }

    pub(super) async fn validate_session_content(&self, token: &str) -> Result<(), RuntimeError> {
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|binding| binding.session && !binding.web)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        binding
            .client
            .call(
                self.project_target(),
                "content_source_validate",
                serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
            )
            .await
            .map_err(channel_error)?;
        self.ensure_content_binding_current(token, &binding.client)
            .await
    }

    pub(crate) async fn validate_web_content(&self, token: &str) -> Result<(), RuntimeError> {
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|b| b.web)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        let verified = async {
            self.ensure_content_binding_current(token, &binding.client)
                .await?;
            binding
                .client
                .call(
                    self.project_target(),
                    "content_source_validate",
                    serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
                )
                .await
                .map_err(channel_error)?;
            self.ensure_content_binding_current(token, &binding.client)
                .await
        }
        .await;
        if verified.is_err() {
            self.release_content_token(token);
        }
        verified
    }

    pub(crate) fn web_lifetime(
        &self,
        token: &str,
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>, RuntimeError> {
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|b| b.web)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        let mut retired = binding.retired.subscribe();
        Ok(Box::pin(async move {
            tokio::select! {
                _ = retired.wait_for(|value| *value) => {},
                () = binding.client.closed() => {},
            }
        }))
    }

    pub(crate) fn receive_web_signal(
        &self,
        token: &str,
        client: &ChannelClient,
        invalid: bool,
    ) -> bool {
        let mut sources = self.content_sources.lock().unwrap();
        let Some(binding) = sources.get(token).filter(|b| {
            b.web && std::ptr::eq(Arc::as_ptr(&b.client), client) && !*b.retired.borrow()
        }) else {
            return false;
        };
        binding.revision.send_modify(|revision| *revision += 1);
        let children: Vec<_> = sources
            .iter()
            .filter(|(_, item)| {
                item.web_parent
                    .as_ref()
                    .is_some_and(|(parent, _)| parent == token)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for child in children {
            if let Some(binding) = sources.remove(&child) {
                self.revoke_released_content(child, binding);
            }
        }

        if invalid {
            if let Some(binding) = sources.remove(token) {
                self.revoke_released_content(token.to_owned(), binding);
            }
        }
        true
    }
    pub(crate) fn release_web_content(&self) {
        let ids = self
            .content_sources
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, binding)| binding.web)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.release_content_token(&id);
        }
    }

    pub(crate) async fn web_resource(
        &self,
        token: &str,
        relative: &str,
        theme: svode_runtime::content_source::web::Theme,
        head: bool,
    ) -> Result<
        (
            svode_runtime::content_source::web::WebResourceDescriptor,
            Option<(
                svode_runtime::channel::ByteStream,
                tokio::sync::OwnedSemaphorePermit,
                std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
            )>,
        ),
        RuntimeError,
    > {
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|b| b.web)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        // Requests from parallel browser resource fetches wait locally; the
        // host gets at most one active web transfer per connection.
        let permit = self
            .web_reads
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        let mut revision = binding.revision.subscribe();
        let current_revision = *revision.borrow_and_update();
        let client = &binding.client;
        let value = client
            .call(
                self.project_target(),
                "content_source_web_resource",
                serde_json::Map::from_iter([
                    ("capabilityToken".into(), json!(token)),
                    ("relative".into(), json!(relative)),
                    ("theme".into(), json!(theme)),
                    ("head".into(), json!(head)),
                ]),
            )
            .await
            .map_err(channel_error)?;
        self.ensure_content_binding_current(token, client).await?;
        let facts: svode_runtime::content_source::web::WebResourceDescriptor =
            serde_json::from_value(value).map_err(|_| RuntimeError::AddressDenied)?;
        if !svode_runtime::content_source::web::allowed_web_mime(&facts.mime) {
            return Err(RuntimeError::AddressDenied);
        }
        if *revision.borrow() != current_revision {
            return Err(RuntimeError::AddressDenied);
        }
        if head {
            if facts.ticket.is_some() {
                return Err(RuntimeError::AddressDenied);
            }
            return Ok((facts, None));
        }
        let ticket = facts.ticket.as_ref().ok_or(RuntimeError::AddressDenied)?;
        let stream = client
            .open_web_resource(self.project_target(), token.into(), ticket.clone())
            .await
            .map_err(channel_error)?;
        self.ensure_content_binding_current(token, client).await?;
        if *revision.borrow() != current_revision || stream.length() != Some(facts.length) {
            return Err(RuntimeError::AddressDenied);
        }
        let failed = stream.failed();
        let cancelled = Box::pin(async move {
            tokio::select! {
                _=revision.wait_for(|value|*value!=current_revision)=>{},
                ()=failed=>{},
            }
        });
        Ok((facts, Some((stream, permit, cancelled))))
    }

    pub(super) fn close(self: &Arc<Self>) {
        self.stopped.send_replace(true);
        let sources = std::mem::take(&mut *self.content_sources.lock().unwrap());
        for binding in sources.into_values() {
            binding.retired.send_replace(true);
        }
        if let Ok(mut state) = self.state.try_lock() {
            state.retire_channel();
        } else {
            // A route can be retired while it owns the async reconnect
            // lock. Once that attempt observes stop, retire any old channel.
            let route = self.clone();
            tauri::async_runtime::spawn(async move {
                route.state.lock().await.retire_channel();
            });
        }
    }

    pub(crate) fn machine_id(&self) -> uuid::Uuid {
        self.address.machine_id
    }

    fn pause(self: &Arc<Self>, phase: ConnectionPhase) {
        if !self.access.send_if_modified(|access| access.suspend(phase)) {
            return;
        }
        self.reconnect_wake.notify_one();
        if let Ok(mut state) = self.state.try_lock() {
            state.retire_channel();
        } else {
            let route = self.clone();
            tauri::async_runtime::spawn(async move {
                let mut state = route.state.lock().await;
                if !state.session.current_access(&route.access.borrow()) {
                    state.retire_channel();
                }
            });
        }
    }

    fn can_connect(&self) -> Result<(), RuntimeError> {
        self.live()?;
        self.access.borrow().check()
    }

    fn live(&self) -> Result<(), RuntimeError> {
        if *self.stopped.borrow() {
            Err(RuntimeError::RuntimeUnavailable)
        } else {
            Ok(())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path, RuntimeError> {
        let ProjectPlacement::Local { canonical, .. } = &self.placement else {
            return Err(RuntimeError::AddressDenied);
        };
        let path = local_spelling(path)
            .strip_prefix(local_spelling(&self.root))
            .or_else(|_| local_spelling(path).strip_prefix(local_spelling(canonical)))
            .map_err(|_| RuntimeError::AddressDenied)?;
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(path)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn relative<'a>(&self, _path: &'a Path) -> Result<&'a Path, RuntimeError> {
        Err(RuntimeError::AddressDenied)
    }

    fn contains(&self, path: &Path) -> bool {
        if self.is_external() {
            return self.is_root(path)
                || path.to_str().is_some_and(|path| {
                    self.spaces
                        .lock()
                        .unwrap()
                        .values()
                        .any(|value| value == path)
                });
        }
        self.relative(path).is_ok()
    }

    fn is_root(&self, path: &Path) -> bool {
        if self.is_external() {
            return path.to_str() == self.root.to_str();
        }
        self.relative(path)
            .is_ok_and(|relative| relative.as_os_str().is_empty())
    }

    fn project_target(&self) -> RequestAddress {
        RequestAddress::Project {
            project: self.address.clone(),
        }
    }

    fn root_target(&self) -> RequestAddress {
        RequestAddress::Space {
            project: self.address.clone(),
            space_id: None,
        }
    }

    fn space_target(&self, path: &Path) -> Result<RequestAddress, RuntimeError> {
        Ok(RequestAddress::Space {
            project: self.address.clone(),
            space_id: self.issued_space_id(path)?,
        })
    }

    fn issued_space_id(&self, path: &Path) -> Result<Option<String>, RuntimeError> {
        if self.is_root(path) {
            return Ok(None);
        }
        let local;
        let key = if self.is_external() {
            path.to_str().ok_or(RuntimeError::AddressDenied)?
        } else {
            local = self.root.join(self.relative(path)?);
            local.to_str().ok_or(RuntimeError::AddressDenied)?
        };
        let spaces = self.spaces.lock().unwrap();
        let (id, _) = spaces
            .iter()
            .find(|(_, issued)| {
                if self.is_external() {
                    issued == &key
                } else {
                    Path::new(issued) == Path::new(key)
                }
            })
            .ok_or(RuntimeError::AddressDenied)?;
        Ok(Some(id.clone()))
    }

    fn install_spaces(&self, value: &mut Value) -> Result<(), RuntimeError> {
        let rows = value
            .as_array_mut()
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        let mut spaces = HashMap::new();
        let mut folders = HashMap::new();
        for row in rows {
            let info = decode::<SpaceInfo>(row.clone())?;
            if let Some(folder) = &info.relative_path {
                folders.insert(info.id.clone(), folder.clone());
            }
            let key = if self.is_external() {
                space_key(&self.address, &info.id)
            } else {
                let relative = self.relative(Path::new(&info.path))?;
                self.root.join(relative).to_string_lossy().into_owned()
            };
            row["path"] = json!(&key);
            if self.is_external() {
                row["id"] = json!(&key);
            }
            spaces.insert(info.id, key);
        }
        *self.spaces.lock().unwrap() = spaces;
        *self.space_folders.lock().unwrap() = folders;
        Ok(())
    }

    /// Convert an issued Space/project key, optionally followed by a relative
    /// artifact path, to a portable path within the selected host project.
    fn relative_wire(&self, path: &str) -> Result<String, RuntimeError> {
        use svode_core::git::path::{RootMode, normalize_repo_relative};
        if !self.is_external() {
            return Ok(self
                .relative(Path::new(path))?
                .to_str()
                .ok_or(RuntimeError::AddressDenied)?
                .replace('\\', "/"));
        }
        fn tail<'a>(path: &'a str, key: &str) -> Option<&'a str> {
            if path == key {
                Some("")
            } else {
                path.strip_prefix(key)?.strip_prefix('/')
            }
        }
        let relative = if let Some(rest) = tail(path, &self.root_key()) {
            rest.to_owned()
        } else {
            let spaces = self.spaces.lock().unwrap();
            let folders = self.space_folders.lock().unwrap();
            let (id, rest) = spaces
                .iter()
                .find_map(|(id, key)| tail(path, key).map(|rest| (id, rest)))
                .ok_or(RuntimeError::AddressDenied)?;
            let folder = folders.get(id).ok_or(RuntimeError::CapabilityUnavailable)?;
            if rest.is_empty() {
                folder.clone()
            } else {
                format!("{folder}/{rest}")
            }
        };
        normalize_repo_relative(&relative, RootMode::Allow).map_err(|_| RuntimeError::AddressDenied)
    }

    /// Chat folder badges retain a trailing separator for their display.
    /// The wire carries the same exact copy/Space path without that marker;
    /// the host checks the actual directory before producing its file URI.
    fn relative_prompt_file(&self, path: &str) -> Result<String, RuntimeError> {
        // A prepared local chat's existing device links refer to files or
        // directories on the same OS machine, not uploaded project files.
        // Preserve their exact path; only the accepting host may read it.
        if self.is_prepared_local() {
            let native = Path::new(path);
            if !native.is_absolute()
                || svode_core::system_path::is_network_path(path)
                || native
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                return Err(RuntimeError::AddressDenied);
            }
            return Ok(path.to_owned());
        }
        let folder = path.ends_with(['/', '\\']);
        let relative = self.relative_wire(path.trim_end_matches(['/', '\\']))?;
        Ok(if folder {
            format!("{relative}/")
        } else {
            relative
        })
    }

    /// Inverse of the project-relative projection; registered child paths
    /// use their issued Space key, not an absolute path of either machine.
    fn artifact_key(&self, relative: &str) -> Result<String, RuntimeError> {
        use svode_core::git::path::{RootMode, normalize_repo_relative};
        let relative = normalize_repo_relative(relative, RootMode::Allow)
            .map_err(|_| RuntimeError::AddressDenied)?;
        // Signals compare the exact issued Space key, including root.
        // Joining the root marker onto a native path would publish `root/.`.
        if relative == "." {
            return Ok(self.root_key());
        }
        if !self.is_external() {
            return Ok(self.root.join(relative).to_string_lossy().into_owned());
        }
        let folders = self.space_folders.lock().unwrap();
        if let Some((id, folder)) = folders.iter().find(|(_, folder)| {
            relative == **folder
                || relative
                    .strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        }) {
            let rest = relative
                .strip_prefix(folder)
                .expect("checked")
                .trim_start_matches('/');
            let key = space_key(&self.address, id);
            return Ok(if rest.is_empty() {
                key
            } else {
                format!("{key}/{rest}")
            });
        }
        Ok(format!("{}/{relative}", self.root_key()))
    }

    /// Scope a host-emitted project-contained path without consulting client
    /// files. The host's absolute path is evidence, not a client path.
    pub(super) fn scope_host_artifact(
        &self,
        host_project: &str,
        path: &str,
    ) -> Result<String, RuntimeError> {
        let root = host_project.replace('\\', "/");
        let path = path.replace('\\', "/");
        let relative = if path == root {
            "."
        } else {
            path.strip_prefix(root.trim_end_matches('/'))
                .and_then(|tail| tail.strip_prefix('/'))
                .ok_or(RuntimeError::AddressDenied)?
        };
        self.artifact_key(relative)
    }

    pub(super) fn matches(&self, target: &Address<'_>, operation: OperationRouting) -> bool {
        match target {
            Address::Host => matches!(
                operation.capability,
                Capability::AgentSessions
                    | Capability::DeviceAgents
                    | Capability::AgentContext
                    | Capability::Actors
                    | Capability::Mcp
                    | Capability::Variables
                    | Capability::Git
            ),
            Address::Project(project) => self.contains(Path::new(project)),
            Address::Space { space, project } | Address::SpaceConfig { space, project } => {
                self.contains(Path::new(space))
                    || project.is_some_and(|path| self.contains(Path::new(path)))
            }
            Address::AgentWorkdir(path) => self.contains(path),
            Address::DocumentPair { source, target } => {
                self.relative_wire(source).is_ok() || self.relative_wire(target).is_ok()
            }
            Address::SpaceSet(spaces) => spaces.iter().any(|path| self.contains(Path::new(path))),
            Address::ReleaseSpace(space) => space.is_some_and(|path| {
                if self.is_external() {
                    is_remote_key(path)
                } else {
                    self.contains(Path::new(path))
                }
            }),
        }
    }

    fn require_client(
        &self,
        state: &Connected,
        client: &Arc<ChannelClient>,
    ) -> Result<(), RuntimeError> {
        self.can_connect()?;
        if state.session.current_access(&self.access.borrow())
            && state
                .client
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, client))
        {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeRestarted)
        }
    }
}

// Canonical Windows roots can carry a verbatim drive prefix. Treat only
// local drive paths as aliases; never rewrite opaque keys or device paths.
#[cfg(any(windows, test))]
fn windows_drive_path(path: &str) -> &str {
    let Some(rest) = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix("//?/"))
    else {
        return path;
    };
    match rest.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => rest,
        _ => path,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn local_spelling(path: &Path) -> &Path {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        return Path::new(windows_drive_path(text));
    }
    path
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, RuntimeError> {
    serde_json::from_value(value).map_err(|error| RuntimeError::InvalidParameters {
        message: error.to_string(),
    })
}

fn channel_error(error: ChannelError) -> RuntimeError {
    match error {
        ChannelError::Operation(error) => error,
        ChannelError::TransferLimit => RuntimeError::TransportBusy,
        error => {
            tracing::debug!(%error, "separate project runtime channel failed");
            RuntimeError::RuntimeUnavailable
        }
    }
}

fn external_channel_open_error(error: ChannelError) -> RuntimeError {
    match error {
        ChannelError::Rejected(svode_protocol::Rejection::IncompatibleGenerations {
            client,
            runtime,
        }) => RuntimeError::IncompatibleRuntime {
            update_host: runtime.max < client.min,
        },
        ChannelError::Rejected(_) => RuntimeError::AddressDenied,
        error => channel_error(error),
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

#[cfg(test)]
mod prepared_placement_tests {
    use super::*;

    #[test]
    fn only_verbatim_drive_paths_alias_local_paths() {
        assert_eq!(
            windows_drive_path(r"\\?\C:\Projects\Experiment\docs"),
            r"C:\Projects\Experiment\docs"
        );
        assert_eq!(
            windows_drive_path("//?/C:/Projects/docs"),
            "C:/Projects/docs"
        );
        for key in [
            r"\\?\UNC\server\share",
            r"\\.\pipe\name",
            r"\\?\C:relative",
            "svode-remote:copy",
        ] {
            assert_eq!(windows_drive_path(key), key);
        }
    }

    #[cfg(windows)]
    #[test]
    fn issued_windows_paths_resolve_against_verbatim_roots() {
        let config = tempfile::tempdir().unwrap();
        let route = RemoteProject::local(
            PathBuf::from(r"C:\alias"),
            PathBuf::from(r"\\?\C:\Projects\Experiment"),
            ProjectAddress {
                machine_id: uuid::Uuid::nil(),
                project_id: "copy".into(),
            },
            Arc::new(LocalControl::new(config.path(), "windows")),
        );
        route
            .spaces
            .lock()
            .unwrap()
            .insert("notes".into(), r"C:\alias\docs".into());
        for path in [
            r"\\?\C:\Projects\Experiment\docs",
            "C:/Projects/Experiment/docs",
            "C:/alias/docs",
        ] {
            assert_eq!(
                route.issued_space_id(Path::new(path)).unwrap().as_deref(),
                Some("notes")
            );
        }
        for path in [
            "C:/Projects/Experiment/documents",
            "C:/alias/../docs",
            "D:/alias/docs",
        ] {
            assert!(route.issued_space_id(Path::new(path)).is_err());
        }
    }

    #[test]
    fn client_only_constructors_leave_runtime_dir_absent_until_explicit_start() {
        let temp = tempfile::tempdir().unwrap();
        let routes = RemoteRoutes::client_only(temp.path().to_path_buf());
        assert!(routes.window("home").is_none());
        assert!(!temp.path().join(".rt").exists());

        let installed = RemoteRoutes::client_only_installed(temp.path().to_path_buf());
        assert!(matches!(
            installed.local_start_intent(),
            Ok(local::LocalHostIntent::ExplicitInstalledStart)
        ));
        assert!(!temp.path().join(".rt").exists());
    }
}
