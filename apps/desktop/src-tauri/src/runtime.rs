//! Desktop's embedded placement and IPC adapter for the runtime registry.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use svode_runtime::identity::{ProjectAddressError, RuntimeHost};
use svode_runtime::pages::operations_host::{PageHost, PagePathChange};
use svode_runtime::signals::Signal;
#[cfg(test)]
use svode_runtime::signals::SignalScope;
use svode_runtime::stream::Stream;
use svode_runtime::subscriptions::{SignalSubscriber, SignalSubscriptions};
use svode_runtime::{Address, AddressResolver, Capability, Request, RuntimeError};
use tauri::ipc::{Channel, InvokeResponseBody, JavaScriptChannelId, Response};
use tauri::{AppHandle, Manager, Webview};

use crate::error::AppError;
use crate::index::IndexState;
use crate::project_runtime::{DesktopProjectHost, ProjectRuntimeState};
use svode_core::index::resolver::SpaceStatus;
use svode_core::project::registry::{RegistryEntry, RegistryError};
use svode_core::system_path::user_facing_path;

const CAPABILITIES: &[Capability] = &[
    Capability::Pages,
    Capability::Collections,
    Capability::Index,
    Capability::AgentSessions,
    Capability::Terminals,
    Capability::Routines,
    Capability::RoutineDefinitions,
    Capability::Projects,
    Capability::ProjectProvisioning,
    Capability::ProjectRemoval,
    Capability::Spaces,
    Capability::ProjectDetails,
    Capability::Git,
    Capability::RepositoryAccess,
    Capability::Apps,
    Capability::AppProcess,
    Capability::AppManifest,
    Capability::Attachments,
    Capability::ContentSource,
    Capability::DeviceAgents,
    Capability::AgentContext,
    Capability::Actors,
    Capability::Storage,
    Capability::Variables,
    Capability::Navigation,
    Capability::NavigationExpansion,
    Capability::PersonalViewQuery,
    Capability::Mcp,
];

pub(crate) mod copy_address;
mod git_credentials;
mod git_transfer;
mod web_viewport;
mod window_connection;

use window_connection::DesktopRequest;
pub(crate) mod identity;
pub(crate) mod remote;

pub(crate) struct LocalRuntime<'a> {
    pub(crate) app: &'a AppHandle,
    pub(crate) host: &'a Arc<RuntimeHost>,
    pub(crate) webview_label: &'a str,
    pub(crate) window_label: &'a str,
    pub(crate) source_epoch: u64,
    pub(crate) stream: Option<Stream>,
    subscriber: Option<Arc<SignalSubscriber>>,
}

impl svode_runtime::session_attachments::SessionAttachmentHost for LocalRuntime<'_> {
    fn attachment_consumer(&self) -> &str {
        self.webview_label
    }
}

impl svode_runtime::attachment_import::AttachmentImportHost for LocalRuntime<'_> {
    fn attachment_imports(&self) -> &svode_runtime::attachment_import::AttachmentImports {
        self.app
            .state::<svode_runtime::attachment_import::AttachmentImports>()
            .inner()
    }
    fn import_consumer(&self) -> &str {
        self.webview_label
    }
    fn import_git(&self) -> &svode_core::git::state::GitRuntime {
        self.app.state::<crate::git::GitState>().inner().runtime()
    }
    fn admits_import_project(&self, project: &Path) -> bool {
        self.app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(self.webview_label)
            == self.source_epoch
            && self
                .app
                .state::<crate::app_windows::AppWindowState>()
                .admits_content_project(self.host, self.window_label, project)
    }
    fn publish_attachment_signal(&self, signal: &svode_runtime::signals::Signal) {
        self.app.state::<RuntimeSignals>().publish(signal);
    }
}

impl svode_runtime::content_source::ContentSourceHost for LocalRuntime<'_> {
    fn sources(&self) -> &svode_runtime::content_source::ContentSourceState {
        self.app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .inner()
    }
    fn source_consumer(&self) -> &str {
        self.webview_label
    }
    fn source_epoch(&self) -> u64 {
        self.source_epoch
    }
    fn admits_source_project(&self, project: &Path) -> bool {
        self.app
            .state::<crate::app_windows::AppWindowState>()
            .admits_content_project(self.host, self.window_label, project)
    }
    fn session_source_owner(&self) -> Option<svode_runtime::agent_sessions::CatalogOwner> {
        Some(svode_runtime::agent_sessions::CatalogOwner::for_host(
            self.host,
        ))
    }
    fn admits_session_source_project(&self, project: &Path) -> bool {
        if self.window_label.starts_with("linked-session:") {
            let id = svode_core::project::registry::find_by_path(self.host.config_dir(), project)
                .ok()
                .map(|entry| entry.id);
            return id.is_some_and(|id| {
                self.app
                    .state::<remote::RemoteRoutes>()
                    .linked
                    .local_consumer_current(self.app, self.window_label, &id)
            });
        }
        self.admits_source_project(project)
    }
    async fn web_source_watch(
        &self,
        project: &Path,
        space: &Path,
    ) -> Result<Option<svode_runtime::watcher::WatchLease>, RuntimeError> {
        svode_runtime::watcher::lease_source_watch(
            DesktopProjectHost(self.app.clone()),
            project.to_path_buf(),
            space.to_path_buf(),
        )
        .await
        .map(Some)
        .map_err(RuntimeError::from)
    }
    fn web_source_notifier(
        &self,
        _project: &Path,
        _space_id: Option<&str>,
    ) -> Result<svode_runtime::content_source::web::Notify, RuntimeError> {
        Ok(web_viewport::notifier(self.app, self.webview_label))
    }
}

impl<'a> LocalRuntime<'a> {
    pub(crate) fn for_import(
        app: &'a AppHandle,
        host: &'a Arc<RuntimeHost>,
        webview_label: &'a str,
        window_label: &'a str,
        source_epoch: u64,
    ) -> Self {
        Self {
            app,
            host,
            webview_label,
            window_label,
            source_epoch,
            stream: None,
            subscriber: None,
        }
    }
}

impl LocalRuntime<'_> {
    pub(crate) fn has_active_signal_connection(&self) -> bool {
        self.subscriber
            .as_ref()
            .is_some_and(|subscriber| subscriber.is_connected())
    }

    pub(crate) async fn registered_project(&self, id: String) -> Result<RegistryEntry, AppError> {
        let host = self.host.clone();
        crate::commands::blocking(move || {
            let address = host.local_project_address(id);
            match host.resolve_project(&address) {
                Ok(project) => Ok(project),
                Err(ProjectAddressError::Registry(RegistryError::NotRegistered)) => {
                    Err(AppError::SpaceNotFound(address.project_id))
                }
                Err(ProjectAddressError::Registry(error)) => Err(error.into()),
                Err(error) => Err(AppError::General(error.to_string())),
            }
        })
        .await
    }

    async fn registered_roots(&self) -> Result<Vec<PathBuf>, AppError> {
        let host = self.host.clone();
        crate::commands::blocking(move || {
            Ok(host
                .projects()?
                .spaces
                .into_iter()
                .map(|entry| PathBuf::from(entry.path))
                .collect())
        })
        .await
    }

    async fn admit_space(&self, space: &str, project: Option<&str>) -> Result<(), AppError> {
        let projects = self.app.state::<ProjectRuntimeState>();
        let space_path = Path::new(space);
        let root = projects.project_for_path(space_path);
        let root = match root {
            Some(root) => root,
            None => {
                // Chat previews and Home can address a registered
                // root before any window opens its index.
                self.registered_roots()
                    .await?
                    .into_iter()
                    .find(|root| same_local_path(root, space_path))
                    .ok_or_else(|| AppError::SpaceNotFound(space.to_owned()))?
            }
        };

        if let Some(project) = project.filter(|project| !project.is_empty())
            && !same_local_path(Path::new(project), &root)
        {
            return Err(AppError::SpaceNotFound(space.to_owned()));
        }

        if !same_local_path(space_path, &root) {
            let index = self.app.state::<IndexState>();
            let cache = index.core.spaces_cache.lock().await;
            let ready = cache.get(&root).is_some_and(|project| {
                project.folder_by_id.iter().any(|(id, folder)| {
                    project.status_by_id.get(id) == Some(&SpaceStatus::Ready)
                        && same_local_path(&root.join(folder), space_path)
                })
            });
            if !ready {
                return Err(AppError::SpaceNotFound(space.to_owned()));
            }
        }
        Ok(())
    }

    async fn admit_space_config(&self, space: &str, project: Option<&str>) -> Result<(), AppError> {
        let projects = self.app.state::<ProjectRuntimeState>();
        // A served Space has already registered its path with the runtime.
        if projects.project_for_path(Path::new(space)).is_some()
            && project != Some("")
            && self.admit_space(space, project).await.is_ok()
        {
            return Ok(());
        }
        let space_path = PathBuf::from(space);
        let mut roots = self.registered_roots().await?;
        if let Some(project) = project {
            roots.retain(|root| same_local_path(root, Path::new(project)));
        }
        let served = crate::commands::blocking(move || {
            Ok(roots.iter().any(|root| {
                same_local_path(root, &space_path)
                    || svode_core::space_config::read(root).is_ok_and(|config| {
                        config
                            .spaces
                            .iter()
                            .flatten()
                            .any(|child| same_local_path(&root.join(&child.path), &space_path))
                    })
            }))
        })
        .await?;
        if !served {
            return Err(AppError::SpaceNotFound(space.to_owned()));
        }
        Ok(())
    }
}

fn same_local_path(a: &Path, b: &Path) -> bool {
    Path::new(&user_facing_path(a)) == Path::new(&user_facing_path(b))
}

impl AddressResolver for LocalRuntime<'_> {
    async fn admit(&self, address: Address<'_>) -> Result<(), AppError> {
        let projects = self.app.state::<ProjectRuntimeState>();
        match address {
            Address::SpaceSet(spaces) => {
                // Closing version groups may outlast the window's project index.
                for space in spaces {
                    self.admit_space_config(space, None).await?;
                }
            }
            Address::Space { space, project } => self.admit_space(space, project).await?,
            Address::SpaceConfig { space, project } => {
                self.admit_space_config(space, project).await?
            }
            Address::Project(project) => {
                let path = Path::new(project);
                let open = projects
                    .project_for_path(path)
                    .is_some_and(|root| same_local_path(&root, path));
                if !open
                    && !self
                        .registered_roots()
                        .await?
                        .iter()
                        .any(|root| same_local_path(root, path))
                {
                    return Err(AppError::SpaceNotFound(project.to_owned()));
                }
            }
            Address::DocumentPair { source, target } => {
                // Link construction is lexical. It does not open either file.
                let source = Path::new(source);
                let target = Path::new(target);
                if !source.is_absolute()
                    || !target.is_absolute()
                    || source
                        .components()
                        .chain(target.components())
                        .any(|part| part == Component::ParentDir)
                {
                    return Err(AppError::PathNotAccessible(source.display().to_string()));
                }
                let source_root = projects.project_for_path(source);
                let target_root = projects.project_for_path(target);
                if source_root.is_some() && source_root == target_root {
                    return Ok(());
                }
                let source = user_facing_path(source);
                let target = user_facing_path(target);
                let registered = self.registered_roots().await?;
                if !registered.iter().any(|root| {
                    Path::new(&source).starts_with(root) && Path::new(&target).starts_with(root)
                }) {
                    return Err(AppError::PathNotAccessible(source));
                }
            }
            // Releasing interest stays valid after a Space's runtime closes.
            Address::ReleaseSpace(_) | Address::AgentWorkdir(_) | Address::Host => {}
        }
        Ok(())
    }
}

pub(crate) struct EmbeddedPathChange {
    app: AppHandle,
    space: String,
    project: Option<String>,
    _guard: svode_runtime::navigation::state::PathChange,
}

impl PagePathChange for EmbeddedPathChange {
    fn moved(&mut self, from: &str, to: &str, _converted: bool) {
        crate::navigation::artifact_moved_in_project(
            &self.app,
            &self.space,
            self.project.as_deref(),
            from,
            to,
        );
    }
}

impl PageHost for LocalRuntime<'_> {
    type Watch = DesktopProjectHost;
    type PathChange = EmbeddedPathChange;

    fn page_index(&self) -> &svode_core::index::state::IndexRuntimeState {
        &self.app.state::<IndexState>().inner().core
    }

    fn page_updates(&self) -> &svode_core::index::update::IndexUpdateState<'static> {
        self.app
            .state::<crate::index::update::IndexUpdateState>()
            .inner()
            .core()
    }

    fn page_nonces(&self) -> &svode_core::page::nonce::WriteNonceRegistry {
        self.app
            .state::<Arc<svode_core::page::nonce::WriteNonceRegistry>>()
            .inner()
    }

    fn page_autocommit(&self) -> &svode_core::git::autocommit::AutocommitService {
        self.app
            .state::<Arc<svode_core::git::autocommit::AutocommitService>>()
            .inner()
    }

    fn page_git_cli(&self) -> Option<svode_core::git::cli::GitCli> {
        crate::git::require_cli(&self.app.state::<crate::git::GitState>()).ok()
    }

    async fn authorize_mutation(
        &self,
        path: &Path,
    ) -> Result<svode_core::git::access::RepositoryAccessSnapshot, AppError> {
        crate::git::access::require_repository_mutation(self.app, path).await
    }

    fn start_path_change(&self, space: &str, project: Option<&str>) -> Self::PathChange {
        EmbeddedPathChange {
            app: self.app.clone(),
            space: space.to_owned(),
            project: project.map(str::to_owned),
            _guard: svode_runtime::navigation::state::path_change_in_project(
                project.map(Path::new),
                space,
            ),
        }
    }

    fn artifact_removed(&self, space: &str, project: Option<&str>) {
        crate::navigation::artifact_removed(self.app, space, project);
    }

    fn watch_host(&self) -> Self::Watch {
        DesktopProjectHost(self.app.clone())
    }

    fn signal_subscriber(&self) -> Option<Arc<SignalSubscriber>> {
        self.subscriber.clone()
    }

    fn executor(&self) -> tokio::runtime::Handle {
        tauri::async_runtime::handle().inner().clone()
    }
}

impl svode_runtime::spaces::SpaceHost for LocalRuntime<'_> {
    fn space_git_runtime(&self) -> &svode_core::git::state::GitRuntime {
        self.app.state::<crate::git::GitState>().inner().runtime()
    }

    fn clone_progress(&self, _: Option<&str>, _: &str) -> Result<Option<Stream>, AppError> {
        Ok(self.stream.clone())
    }

    async fn download_materialized_space(&self, project: &Path, id: &str) {
        match self
            .app
            .state::<IndexState>()
            .key_for_project_space_id(project, Some(id))
            .await
        {
            Ok(key) => crate::storage::lfs::download_in_background(self.app, key),
            Err(error) => tracing::warn!("post-clone LFS download: key resolution failed: {error}"),
        }
    }
}

#[tauri::command]
pub(crate) async fn runtime_request(
    webview: Webview,
    request: DesktopRequest,
    channel: Option<JavaScriptChannelId>,
    connection_id: Option<u64>,
    copy_session: Option<u64>,
) -> Result<Response, RuntimeError> {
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
        DesktopRequest::GitCredentials(request) => (request.into_runtime(), true),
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
    let body = match request {
        Request::Call { operation, params } => {
            // Native OS handoff consumes the proof inside Desktop. It is
            // not a generic renderer path lookup operation.
            if matches!(
                operation.as_str(),
                "content_source_native_path"
                    | svode_runtime::project_open::LOCAL_NATIVE_PROJECT_PATH
                    | svode_runtime::project_open::LOCAL_CONFIG_REPAIR_READ
                    | svode_runtime::project_open::LOCAL_CONFIG_REPAIR_RESOLVE
            ) {
                return Err(RuntimeError::AddressDenied);
            }
            let _topology = if operation == "delete_project" {
                crate::native_quit::topology_change(app)?
            } else {
                None
            };
            // The prepared client-only Home reads the server catalogue. The
            // production constructor is unchanged until the atomic cutover.
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if operation == "list_projects" && app.state::<remote::RemoteRoutes>().is_client_only()
            {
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
            let snapshot_proof = if matches!(
                operation.as_str(),
                "agent_sessions_list" | "agent_sessions_refresh"
            ) {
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
            if app.state::<remote::RemoteRoutes>().is_client_only() {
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
                .try_prepared_host_variables(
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
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(result) = app
                .state::<remote::RemoteRoutes>()
                .try_prepared_host_git(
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
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(result) = app
                .state::<remote::RemoteRoutes>()
                .try_prepared_host_device_agents(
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
            let navigation = if operation.starts_with("navigation_") {
                remote::linked_sessions::validate_navigation(app, window_label, &operation, &params)
                    .await?
            } else {
                None
            };
            // Home can show the passive catalogue of a saved remote copy
            // without assigning that copy to the window or starting agents.
            if (operation == "agent_sessions_list_saved"
                || (is_personal_navigation_operation(&operation) && copy_session.is_none()))
                && let Some(key) = params
                    .get("projectPath")
                    .and_then(serde_json::Value::as_str)
                && copy_address::is_remote_key(key)
                && (operation == "agent_sessions_list_saved"
                    || !app
                        .state::<remote::RemoteRoutes>()
                        .window(window_label)
                        .is_some_and(|route| route.root_key() == key))
            {
                let route = remote::linked_sessions::saved_remote_route(app, key).await?;
                let result = match &navigation {
                    Some(admission) => route.call_navigation(&operation, params, admission).await,
                    None => route.call(&operation, params, None).await,
                };
                let result = route
                    .describe_action_error(result, app.package_info())
                    .await;
                route.close();
                if app.state::<remote::RemoteRoutes>().is_client_only() {
                    if app
                        .state::<svode_runtime::content_source::ContentSourceState>()
                        .epoch(window_label)
                        != source_epoch
                    {
                        return Err(RuntimeError::RuntimeRestarted);
                    }
                    if operation == "agent_sessions_list_saved" {
                        return Ok(Response::new(InvokeResponseBody::Json(
                            remote::linked_sessions::read_only_session_snapshot(result?)
                                .to_string(),
                        )));
                    }
                }
                return Ok(Response::new(InvokeResponseBody::Json(result?.to_string())));
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let saved_search = app
                .state::<remote::RemoteRoutes>()
                .saved_local_search_path(window_label, &operation, &params, copy_session)?;
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(path) = saved_search.as_deref().or_else(|| {
                if app.state::<remote::RemoteRoutes>().is_client_only()
                    && (operation == "agent_sessions_list_saved"
                        || (is_personal_navigation_operation(&operation) && copy_session.is_none()))
                {
                    params
                        .get("projectPath")
                        .and_then(serde_json::Value::as_str)
                        .filter(|path| !copy_address::is_remote_key(path))
                        .filter(|path| {
                            operation == "agent_sessions_list_saved"
                                || !app
                                    .state::<remote::RemoteRoutes>()
                                    .window(window_label)
                                    .is_some_and(|route| route.root_key() == *path)
                        })
                } else {
                    None
                }
            }) {
                let route = if saved_search.is_some() {
                    app.state::<remote::RemoteRoutes>()
                        .saved_local_search_route(path)
                        .await?
                } else {
                    remote::linked_sessions::saved_local_route(app, path).await?
                };
                if saved_search.is_some()
                    && app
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
                    remote::linked_sessions::read_only_session_snapshot(result)
                } else {
                    result
                };
                return Ok(Response::new(InvokeResponseBody::Json(result.to_string())));
            }
            // These legacy expansion operations are device-private. When a
            // separate owner serves this local project, use the client's
            // own presentation store, not the host navigation state file.
            if !app.state::<remote::RemoteRoutes>().is_client_only()
                && matches!(
                    operation.as_str(),
                    "navigation_expanded_paths" | "navigation_save_expanded_paths"
                )
                && let Some(space) = params.get("space").and_then(serde_json::Value::as_str)
                && app
                    .state::<remote::RemoteRoutes>()
                    .separate(Path::new(space))
            {
                return Ok(Response::new(InvokeResponseBody::Json(
                    r#"{"privateClient":true}"#.into(),
                )));
            }
            if let Some(remote) = remote_call_route(app, window_label, &operation, &params)? {
                if (copy_session.is_some()
                    || (credential_request && remote.copy_session().is_some()))
                    && copy_session != remote.copy_session()
                {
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
                if operation != "terminal_spawn_session"
                    && !app
                        .state::<remote::RemoteRoutes>()
                        .current(window_label, &remote)
                {
                    return Err(RuntimeError::RuntimeRestarted);
                }
                if matches!(
                    operation.as_str(),
                    "agent_sessions_list" | "agent_sessions_refresh"
                ) && let Ok(value) = &result
                {
                    remote::linked_sessions::capture_active_snapshot(
                        app,
                        window_label,
                        snapshot_proof.as_ref(),
                        value,
                    )
                    .await;
                }
                return Ok(Response::new(InvokeResponseBody::Json(result?.to_string())));
            }
            if copy_session.is_some() {
                return Err(RuntimeError::RuntimeRestarted);
            }
            let params = if let Some(admission) = &navigation {
                admission.embedded_params(&operation, &params)?
            } else {
                if copy_address::has_remote_path_argument(&params) {
                    return Err(RuntimeError::CapabilityUnavailable);
                }
                params
            };
            let embedded = app.state::<identity::EmbeddedHost>();
            let host = embedded.get().await?;
            if let Some(admission) = &navigation {
                admission.require_current()?;
            }
            let connection = host.embedded_connection();
            let work = host.embedded_version_work(
                &crate::git::delivery::runtime(app),
                &connection,
                &operation,
                &params,
            )?;
            let local = LocalRuntime {
                app,
                host,
                webview_label: label,
                window_label,
                source_epoch,
                stream,
                subscriber: connection_id.and_then(|id| signals.subscriber(label, id)),
            };
            let body = svode_runtime::identity::scope_version_work(
                work,
                svode_runtime::dispatch(&connection, &local, CAPABILITIES, &operation, params),
            )
            .await?;
            if matches!(
                operation.as_str(),
                "content_source_issue" | "content_source_validate"
            ) && app
                .state::<svode_runtime::content_source::ContentSourceState>()
                .epoch(label)
                != source_epoch
            {
                return Err(RuntimeError::AddressDenied);
            }
            if matches!(
                operation.as_str(),
                "agent_sessions_list" | "agent_sessions_refresh"
            ) && let Ok(value) = serde_json::from_str(&body)
            {
                remote::linked_sessions::capture_active_snapshot(
                    app,
                    window_label,
                    snapshot_proof.as_ref(),
                    &value,
                )
                .await;
            }
            body
        }
        Request::SetSignalInterest { scope, enabled } => {
            let subscriber = connection_id
                .and_then(|id| signals.subscriber(label, id))
                .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?;
            // Own-installation execution-host invalidations are relayed
            // by the retained host. An external execution-host subscription
            // must carry its exact copy session and use that project's route.
            if app.state::<remote::RemoteRoutes>().is_client_only()
                && copy_session.is_none()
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
            // Home invalidations in the prepared client-only composition
            // come from the retained host relay. Subscribing a renderer
            // must never instantiate the old embedded host or enrol a new
            // automation hold.
            if app.state::<remote::RemoteRoutes>().is_client_only()
                && matches!(&scope, svode_runtime::signals::SignalScope::Host)
            {
                subscriber.set_signal_interest(scope, enabled)?;
                return Ok(Response::new(InvokeResponseBody::Json("null".into())));
            }
            // A missing/mismatched prepared route must not acquire an embedded
            // host merely because a window subscribes before its data read.
            if app.state::<remote::RemoteRoutes>().is_client_only() {
                return Err(RuntimeError::AddressDenied);
            }
            if app
                .state::<remote::RemoteRoutes>()
                .separate_address(&scope.address())
            {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            if copy_address::is_remote_address(&scope.address()) {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            if enabled {
                let embedded = app.state::<identity::EmbeddedHost>();
                let host = embedded.get().await?;
                LocalRuntime {
                    app,
                    host,
                    webview_label: label,
                    window_label,
                    source_epoch,
                    stream: None,
                    subscriber: None,
                }
                .admit(scope.address())
                .await?;
            }
            subscriber.set_signal_interest(scope, enabled)?;
            "null".to_owned()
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

fn is_personal_navigation_operation(operation: &str) -> bool {
    matches!(
        operation,
        "navigation_read"
            | "navigation_pin"
            | "navigation_keep"
            | "navigation_unpin"
            | "navigation_unkeep"
            | "navigation_forget"
            | "navigation_retitle"
            | "navigation_describe"
    )
}

fn remote_call_route(
    app: &AppHandle,
    window: &str,
    operation: &str,
    params: &serde_json::Value,
) -> Result<Option<Arc<remote::RemoteProject>>, RuntimeError> {
    let routes = app.state::<remote::RemoteRoutes>();
    if !routes.may_route(window, params) {
        return Ok(None);
    }
    // This passive Home read explicitly addresses a local project, even
    // while another copy is active. A known separate owner still fences
    // the embedded owner.
    if !routes.is_client_only()
        && (operation == "agent_sessions_list_saved" || is_personal_navigation_operation(operation))
        && let Some(path) = params
            .get("projectPath")
            .and_then(serde_json::Value::as_str)
        && !copy_address::is_remote_key(path)
        && !routes.separate(Path::new(path))
        && routes
            .window(window)
            .is_some_and(|route| route.is_external())
    {
        return Ok(None);
    }
    routes.route_call(window, operation, params)
}

#[cfg_attr(test, derive(Default))]
pub(crate) struct RuntimeSignals {
    subscriptions: Arc<SignalSubscriptions>,
    git_transfers: svode_runtime::git::service::GitTransfers,
    channels: std::sync::Mutex<
        std::collections::HashMap<String, Channel<tauri::ipc::InvokeResponseBody>>,
    >,
}

impl RuntimeSignals {
    pub(crate) fn new(git_transfers: svode_runtime::git::service::GitTransfers) -> Self {
        Self {
            subscriptions: Default::default(),
            git_transfers,
            channels: Default::default(),
        }
    }

    fn connect(&self, label: &str, channel: Channel<InvokeResponseBody>) -> u64 {
        self.channels
            .lock()
            .unwrap()
            .insert(label.to_owned(), channel.clone());
        let executor = tauri::async_runtime::handle();
        let (id, previous) = self
            .subscriptions
            .connect(executor.inner(), label, move |signal| {
                if let Ok(body) = serde_json::to_string(signal)
                    && let Err(error) = channel.send(InvokeResponseBody::Json(body))
                {
                    tracing::debug!("runtime signal receiver is unavailable: {error}");
                }
            });
        self.release_transfers(previous);
        id
    }

    fn subscriber(&self, label: &str, id: u64) -> Option<Arc<SignalSubscriber>> {
        self.subscriptions.subscriber(label, id)
    }

    fn deliver_remote(&self, label: &str, signal: serde_json::Value) {
        let channel = self.channels.lock().unwrap().get(label).cloned();
        if let Some(channel) = channel {
            let _ = channel.send(InvokeResponseBody::Json(signal.to_string()));
        }
    }

    pub(crate) fn release(&self, label: &str) {
        self.channels.lock().unwrap().remove(label);
        let executor = tauri::async_runtime::handle();
        self.release_transfers(self.subscriptions.disconnect(executor.inner(), label));
    }

    fn release_transfers(&self, connection: Option<u64>) {
        if let Some(id) = connection {
            self.git_transfers.release_connection(id);
        }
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

    /// Reuse the exact renderer-interest owner for prepared Home relays,
    /// without retaining an AppHandle (and thus the route owner itself).
    #[allow(dead_code, reason = "prepared target, activated in 7.3c/7.6")]
    pub(crate) fn home_catalogue_delivery(&self) -> impl Fn(Signal) + Send + Sync + 'static {
        let subscriptions = self.subscriptions.clone();
        move |signal| subscriptions.publish(&signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_runtime::Connection;

    #[test]
    fn dispatch_future_does_not_store_host_operations_inline() {
        fn future_size<F: std::future::Future>(
            _: impl Fn(
                &'static Connection,
                &'static LocalRuntime<'static>,
                &'static [Capability],
                &'static str,
                serde_json::Value,
            ) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        let size = future_size(svode_runtime::dispatch);
        assert!(size <= 4096, "runtime dispatch future uses {size} bytes");
    }

    #[test]
    fn requests_for_a_replaced_connection_do_not_get_the_new_subscriber() {
        let signals = RuntimeSignals::default();
        let old_id = signals.connect("main", Channel::new(|_| Ok(())));
        let id = signals.connect("main", Channel::new(|_| Ok(())));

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

    #[cfg(windows)]
    #[test]
    fn issued_windows_paths_resolve_against_verbatim_roots() {
        assert!(same_local_path(
            Path::new(r"\\?\C:\Projects\Experiment\docs"),
            Path::new("C:/Projects/Experiment/docs"),
        ));
        assert!(!same_local_path(
            Path::new(r"\\?\C:\Projects\Experiment\docs"),
            Path::new("C:/Projects/Experiment/documents"),
        ));
    }
}
