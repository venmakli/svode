use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_agents::AgentRuntimeError;
use svode_agents::host::AgentSetupHost;
use svode_agents::host::sessions::{AgentClientId, AgentSessionHost};
use svode_agents::identity::SessionKey;
use svode_agents::prompt::PromptPart;
use svode_agents::turns::TurnHold;
use svode_core::git::access::RepositoryAccessSnapshot;
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::cli::GitCli;
use svode_core::git::path::contained_file;
use svode_core::index::{state::IndexRuntimeState, update::IndexUpdateState};
use svode_core::page::nonce::WriteNonceRegistry;
use svode_protocol::{Capability, RuntimeError, StreamQuery, stream::PositionedItem};
use svode_runtime::agent_sessions::catalog::AgentSession;
use svode_runtime::agent_sessions::operations_host::AgentHost;
use svode_runtime::agent_sessions::{
    AgentSessionCatalog, CatalogTerminals, session_origin_project,
};
use svode_runtime::channel::{ChannelStreamProvider, ResolvedAddress, StreamSource};
use svode_runtime::error::AppError;
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::{Lifecycle, Work};
use svode_runtime::pages::operations_host::{PageHost, PagePathChange};
use svode_runtime::signals::{ContentRelocation, Signal};
use svode_runtime::stream::Stream;
use svode_runtime::subscriptions::{SignalSubscriber, SignalSubscriptions};
use svode_runtime::watcher::WatchHost;
use svode_runtime::{
    Address, AddressResolver, ChannelRegistry, Connection, agent_sessions, pages, project_details,
};
use tokio::runtime::Handle;

use super::{
    access::{CallerAuthority, ProjectAccess},
    project_host::ProjectPlacement,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod routine_execution;

static NEXT_TERMINAL_CLIENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) struct ClientPlacement {
    placement: ProjectPlacement,
    client: AgentClientId,
    terminal_connection: String,
    authority: CallerAuthority,
    credential_identity: String,
    source_caller: svode_core::runtime::identity::CallerIdentity,
    subscriber: Option<Arc<SignalSubscriber>>,
    lifecycle: Lifecycle,
    clone_progress: svode_runtime::spaces::CloneProgressStreams,
    provisioning_access: Option<ProjectAccess>,
    imports: svode_runtime::attachment_import::AttachmentImports,
    context_handles:
        std::sync::Mutex<std::collections::HashMap<String, std::collections::HashSet<String>>>,
}

impl ClientPlacement {
    pub(super) fn new(
        placement: ProjectPlacement,
        subscriber: Option<Arc<SignalSubscriber>>,
        lifecycle: Lifecycle,
        provisioning_access: Option<ProjectAccess>,
        authority: CallerAuthority,
        credential_identity: String,
        source_caller: svode_core::runtime::identity::CallerIdentity,
    ) -> Self {
        let client = placement.agents().open_client();
        Self {
            placement,
            client,
            terminal_connection: NEXT_TERMINAL_CLIENT
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .to_string(),
            authority,
            credential_identity,
            source_caller,
            subscriber,
            lifecycle,
            clone_progress: Default::default(),
            provisioning_access,
            context_handles: Default::default(),
            imports: Default::default(),
        }
    }

    pub(super) fn registry(
        placement: ProjectPlacement,
        subscriber: Option<Arc<SignalSubscriber>>,
        lifecycle: Lifecycle,
        local_access: Option<ProjectAccess>,
        provisioning_access: Option<ProjectAccess>,
        authority: CallerAuthority,
        credential_identity: String,
        source_caller: svode_core::runtime::identity::CallerIdentity,
    ) -> ChannelRegistry {
        let host = Arc::new(Self::new(
            placement,
            subscriber,
            lifecycle.clone(),
            provisioning_access.clone(),
            authority,
            credential_identity,
            source_caller,
        ));
        let mut capabilities = vec![
            pages::Operation::bind_channel(host.clone())
                .expect("Pages have a complete channel binding"),
            project_details::Operation::bind_channel(host.clone())
                .expect("ProjectDetails has a complete channel binding"),
            svode_runtime::spaces::Operation::bind_channel(host.clone())
                .expect("Spaces have a complete channel binding"),
            svode_runtime::index::Operation::bind_channel(host.clone())
                .expect("Index has a complete channel binding"),
            svode_runtime::git::channel_projection::bind_channel(host.clone())
                .expect("Git has a complete channel binding"),
            svode_runtime::git::access::Operation::bind_channel(host.clone())
                .expect("RepositoryAccess has a complete channel binding"),
            svode_runtime::collections::Operation::bind_channel(host.clone())
                .expect("Collections have a complete channel binding"),
            svode_runtime::attachments::Operation::bind_channel(host.clone())
                .expect("Attachments have a complete channel binding"),
            svode_runtime::content_source::Operation::bind_channel(host.clone())
                .expect("ContentSource has a complete channel binding"),
            svode_runtime::attachment_import::Operation::bind_channel(host.clone())
                .expect("AttachmentImport has a complete channel binding"),
            svode_runtime::session_attachments::Operation::bind_channel(host.clone())
                .expect("SessionAttachments has a complete channel binding"),
            svode_runtime::app_manifest::Operation::bind_channel(host.clone())
                .expect("AppManifest has a complete channel binding"),
            svode_runtime::app_process::Operation::bind_channel(host.clone())
                .expect("AppProcess has a complete channel binding"),
            svode_runtime::device_agents::Operation::bind_channel(host.clone())
                .expect("DeviceAgents has a complete channel binding"),
            svode_runtime::agent_context::Operation::bind_channel(host.clone())
                .expect("AgentContext has a complete channel binding"),
            svode_runtime::actors::Operation::bind_channel(host.clone())
                .expect("Actors has a complete channel binding"),
            svode_runtime::routines::Operation::bind_channel(host.clone())
                .expect("Routines definitions have a complete channel binding"),
            svode_runtime::mcp::Operation::bind_channel(host.clone())
                .expect("Mcp has a complete channel binding"),
            svode_runtime::storage::Operation::bind_channel(host.clone())
                .expect("Storage has a complete channel binding"),
            svode_runtime::variables::Operation::bind_channel(host.clone())
                .expect("Variables has a complete channel binding"),
            svode_runtime::navigation::Operation::bind_channel(host.clone())
                .expect("Navigation has a complete channel binding"),
            svode_runtime::personal_view::Operation::bind_channel(host.clone())
                .expect("Personal view query has a complete channel binding"),
            svode_runtime::terminal::Operation::bind_channel(host.clone())
                .expect("Terminals have a complete channel binding"),
            agent_sessions::Operation::bind_channel(host.clone())
                .expect("AgentSessions has a complete channel binding"),
        ];
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if authority.is_local() {
            capabilities.push(
                svode_runtime::routine_execution::Operation::bind_channel(host.clone())
                    .expect("Routines execution has a complete channel binding"),
            );
        }
        if authority.is_local() {
            capabilities.push(
                svode_runtime::navigation_expansion::Operation::bind_channel(host.clone())
                    .expect("Navigation expansion has a complete channel binding"),
            );
        }
        if provisioning_access.is_some() {
            capabilities.push(
                svode_runtime::project_provisioning::Operation::bind_channel(host.clone())
                    .expect("complete project provisioning binding"),
            );
            capabilities.push(
                svode_runtime::project_removal::Operation::bind_channel(host.clone())
                    .expect("complete project removal binding"),
            );
        }
        if let Some(access) = local_access {
            let folder = access.clone();
            let registered = access.clone();
            let repair = access.clone();
            let recheck = access.clone();
            let repair_host = host.clone();
            capabilities.push(svode_runtime::project_open::bind(
                host.placement.runtime_handle(),
                lifecycle.clone(),
                move |path| {
                    let access = access.clone();
                    async move { access.open(path).await.map_err(RuntimeError::from) }
                },
                move |path| {
                    let access = folder.clone();
                    async move { access.open_folder(path).await.map_err(RuntimeError::from) }
                },
                move |address, expected_path, record_open| {
                    let access = registered.clone();
                    async move {
                        access
                            .select(
                                svode_runtime::project_open::ProjectSelection::Registered {
                                    address,
                                },
                                CallerAuthority::Local,
                                record_open,
                                Some(expected_path),
                            )
                            .await
                    }
                },
                move |address, path, canonical, action| {
                    let access = repair.clone();
                    let host = repair_host.clone();
                    async move {
                        access
                            .repair_config(address, path, canonical, action, host.as_ref())
                            .await
                    }
                },
                move || {
                    let access = recheck.clone();
                    async move { access.recheck_startup().await }
                },
            ));
        }
        let registry = ChannelRegistry::new(capabilities)
            .with_git_runtime(host.placement.git_runtime_handle())
            .with_lifecycle(lifecycle)
            .with_streams(host.clone())
            .with_uploads(host.clone());
        if authority.is_local() {
            registry
                .with_local_registered_metadata()
                .with_local_sign_in(
                    host.placement.setup().clone(),
                    host.placement.terminals().clone(),
                    host.placement.runtime_handle(),
                    host.terminal_connection.clone(),
                    {
                        let signals = host.placement.signals().clone();
                        Arc::new(move || {
                            signals.publish(&Signal::DeviceAgents(
                                svode_runtime::signals::DeviceAgentSignal::EnabledChanged(()),
                            ))
                        })
                    },
                )
        } else {
            registry
        }
    }
}

impl Drop for ClientPlacement {
    fn drop(&mut self) {
        self.placement
            .identity()
            .session_attachments()
            .release_consumer(&self.terminal_connection);
        self.placement
            .sources()
            .retire_channel(&self.terminal_connection);
        self.placement
            .git_service()
            .release_client(&self.terminal_connection);
        self.placement
            .identity()
            .queues()
            .release_client(self.client);
        self.placement.agents().release_client(self.client);
        self.placement
            .terminals()
            .detach_client(&self.terminal_connection);
    }
}

impl AddressResolver for ClientPlacement {
    async fn admit_operation(&self, operation: &str, address: Address<'_>) -> Result<(), AppError> {
        if self.authority.is_local()
            && svode_runtime::project_open::registered_metadata_operation(operation)
            && let Address::Project(path) = address
        {
            let path = PathBuf::from(path);
            if !self.placement.projects().startup_allows_path(&path) {
                return Err(AppError::PathNotAccessible(path.display().to_string()));
            }
            let search = svode_runtime::project_open::registered_search_operation(operation);
            if search && self.placement.serves(&path) {
                return Ok(());
            }
            let config = self.placement.identity().config_dir().to_owned();
            return tokio::task::spawn_blocking(move || {
                svode_core::project::registry::find_by_path(&config, &path)?;
                // Search's result preflight must not admit a stale result
                // just because its file survived an unreadable root config.
                if search {
                    svode_core::space_config::read(&path)?;
                }
                Ok(())
            })
            .await
            .map_err(|e| AppError::General(e.to_string()))?;
        }
        self.admit(address).await
    }

    async fn admit(&self, address: Address<'_>) -> Result<(), AppError> {
        let served = match address {
            Address::Host | Address::ReleaseSpace(_) => true,
            Address::Project(path) => self.placement.serves(Path::new(path)),
            Address::Space { space, project } | Address::SpaceConfig { space, project } => {
                // The channel resolved this Space within its issued project.
                // A nested served project does not supersede that address.
                if let Some(project) = project {
                    Path::new(space).starts_with(Path::new(project))
                        && self.placement.serves(Path::new(project))
                } else {
                    self.placement
                        .projects()
                        .project_for_path(Path::new(space))
                        .is_some_and(|root| self.placement.serves(&root))
                }
            }
            Address::AgentWorkdir(cwd) => self
                .placement
                .projects()
                .project_for_path(cwd)
                .is_some_and(|root| self.placement.serves(&root)),
            Address::DocumentPair { source, target } => {
                let projects = self.placement.projects();
                projects
                    .project_for_path(Path::new(source))
                    .is_some_and(|root| {
                        projects.project_for_path(Path::new(target)).as_ref() == Some(&root)
                            && self.placement.serves(&root)
                    })
            }
            Address::SpaceSet(spaces) => matches!(spaces, [space] if self.placement
                .projects().project_for_path(Path::new(space))
                .is_some_and(|root| self.placement.serves(&root))),
        };
        if !served {
            return Err(AppError::PathNotAccessible(
                "Project is outside this runtime's service".into(),
            ));
        }
        Ok(())
    }
}

impl svode_runtime::git::operations_host::GitOperationHost for ClientPlacement {
    fn git_service(&self) -> &svode_runtime::git::service::GitService {
        self.placement.git_service().as_ref()
    }
    fn git_client_id(&self) -> &str {
        &self.terminal_connection
    }
    fn local_git_config_allowed(&self) -> bool {
        self.authority.is_local()
    }
    // These placements are created only for the authenticated local OS
    // owner or the personal SSH owner device. Agent projection is denied.
    fn git_credentials_allowed(&self) -> bool {
        true
    }
    fn git_credential_identity(&self) -> String {
        self.credential_identity.clone()
    }
    fn git_credential_machine(&self) -> String {
        self.placement.identity().identity().machine.name.clone()
    }
    fn channel_observer(&self) -> bool {
        true
    }
}

impl svode_runtime::git::GitTransferOperations for ClientPlacement {
    async fn subscribe_git_transfer(&self, _project_path: String) -> Result<u64, AppError> {
        Err(AppError::RuntimeCapabilityUnavailable)
    }
    async fn unsubscribe_git_transfer(
        &self,
        _subscription_id: u64,
        _project_path: Option<String>,
    ) -> Result<(), AppError> {
        Err(AppError::RuntimeCapabilityUnavailable)
    }
}

impl svode_runtime::git::access::RepositoryAccessOperations for ClientPlacement {
    async fn repository_access_get(
        &self,
        space_path: String,
    ) -> Result<RepositoryAccessSnapshot, AppError> {
        self.placement
            .repository_access(Path::new(&space_path))
            .await
    }
    async fn repository_access_activate(
        &self,
        space_path: String,
    ) -> Result<RepositoryAccessSnapshot, AppError> {
        self.placement
            .verify_access(Path::new(&space_path), true)
            .await
    }
    async fn repository_access_verify(
        &self,
        space_path: String,
    ) -> Result<RepositoryAccessSnapshot, AppError> {
        self.placement
            .verify_access(Path::new(&space_path), false)
            .await
    }
}

impl PageHost for ClientPlacement {
    type Watch = ProjectPlacement;
    type PathChange = PathChange;

    fn page_index(&self) -> &IndexRuntimeState {
        self.placement.projects().index()
    }

    fn page_updates(&self) -> &IndexUpdateState<'static> {
        self.placement.projects().index_updates()
    }

    fn page_nonces(&self) -> &WriteNonceRegistry {
        self.placement.write_nonces()
    }

    fn page_autocommit(&self) -> &AutocommitService {
        self.placement.autocommit()
    }

    fn page_git_cli(&self) -> Option<GitCli> {
        self.placement.watch_git_cli().ok()
    }

    async fn authorize_mutation(&self, path: &Path) -> Result<RepositoryAccessSnapshot, AppError> {
        self.placement
            .authorize_repository(path)
            .await
            .map_err(|error| svode_runtime::git::access::mutation_error(error, path))
    }

    fn start_path_change(&self, space: &str, project: Option<&str>) -> Self::PathChange {
        self.placement
            .publish_signal(&Signal::relocation(space.to_owned(), None));
        PathChange {
            signals: self.placement.signals().clone(),
            space: space.to_owned(),
            moves: Vec::new(),
            project: project.map(str::to_owned),
            _navigation: svode_runtime::navigation::state::path_change_in_project(
                project.map(Path::new),
                space,
            ),
        }
    }

    fn artifact_removed(&self, space: &str, project: Option<&str>) {
        notify_navigation(
            self.placement.signals(),
            svode_runtime::navigation::state::refresh_in_project(
                project.map(Path::new),
                Path::new(space),
            ),
        );
    }

    fn watch_host(&self) -> ProjectPlacement {
        self.placement.clone()
    }

    fn signal_subscriber(&self) -> Option<Arc<SignalSubscriber>> {
        self.subscriber.clone()
    }

    fn executor(&self) -> Handle {
        self.placement.executor().clone()
    }
}

pub(super) struct PathChange {
    signals: Arc<SignalSubscriptions>,
    space: String,
    moves: Vec<ContentRelocation>,
    project: Option<String>,
    _navigation: svode_runtime::navigation::state::PathChange,
}

impl PagePathChange for PathChange {
    fn moved(&mut self, from: &str, to: &str, converted: bool) {
        notify_navigation(
            &self.signals,
            svode_runtime::navigation::state::retarget_in_project(
                self.project.as_deref().map(Path::new),
                Path::new(&self.space),
                from,
                to,
            ),
        );
        if from != to {
            self.moves.push(ContentRelocation {
                from: from.into(),
                to: to.into(),
                converted,
            });
        }
    }
}

impl Drop for PathChange {
    fn drop(&mut self) {
        self.signals
            .publish(&Signal::relocation(self.space.clone(), Some(&self.moves)));
    }
}

impl svode_runtime::device_agents::host::DeviceAgentHost for ClientPlacement {
    fn publish_device_agent_signal(&self, signal: svode_runtime::signals::DeviceAgentSignal) {
        self.placement
            .signals()
            .publish(&Signal::DeviceAgents(signal));
    }
}

impl svode_runtime::agent_context::host::ContextHost for ClientPlacement {
    fn context(&self) -> &svode_runtime::agent_context::state::AgentContextState {
        self.placement.context()
    }

    fn publish_context_handles(
        &self,
        snapshot: &svode_core::agent_context::model::AgentContextSnapshot,
        epoch: u64,
    ) {
        self.placement.sources().publish_skill_handles(
            &self.terminal_connection,
            self.context(),
            snapshot,
            epoch,
        );
        let project = snapshot.content.project_root.clone();
        let ids = snapshot
            .content
            .items
            .iter()
            .flat_map(|item| std::iter::once(item).chain(&item.components))
            .map(|item| item.id.clone())
            .collect::<std::collections::HashSet<_>>();
        self.context_handles
            .lock()
            .unwrap()
            .entry(project)
            .or_default()
            .extend(ids);
    }

    fn context_source_admission(
        &self,
        project: &Path,
        target: &Path,
        item_id: &str,
    ) -> Option<svode_runtime::agent_context::state::SkillReadAdmission> {
        if !self.placement.serves(project) {
            return None;
        }
        self.placement
            .sources()
            .skill_handle(&self.terminal_connection, project, target, item_id)
    }
    fn admits_context_handle(&self, item_id: &str) -> bool {
        self.context_handles
            .lock()
            .unwrap()
            .iter()
            .any(|(project, ids)| {
                self.placement.serves(Path::new(project)) && ids.contains(item_id)
            })
    }
}

impl svode_runtime::actors::host::ActorHost for ClientPlacement {
    fn actor_local_git_config_allowed(&self) -> bool {
        self.authority.is_local()
    }
    fn actor_git(&self) -> &svode_core::git::state::GitRuntime {
        self.placement.git_runtime()
    }
    fn actor_catalog(&self) -> &svode_core::actors::resolver::ActorCatalogState {
        self.placement.actor_catalog()
    }
    fn actor_access(&self) -> &svode_core::git::access::RepositoryAccessState {
        self.placement.actor_access()
    }
    fn actor_autocommit(&self) -> &AutocommitService {
        self.placement.autocommit()
    }
    fn access_store_path(&self) -> Result<PathBuf, AppError> {
        Ok(self
            .placement
            .identity()
            .config_dir()
            .join(svode_core::git::access::ACCESS_STORE_FILE))
    }
    fn emit_actor_published(&self, repository: &Path, generation: u64) {
        match self
            .placement
            .actor_catalog()
            .published_invalidation(repository, generation)
        {
            Ok(evidence) => {
                for signal in self
                    .placement
                    .projects()
                    .actor_invalidation_signals(repository, evidence)
                {
                    self.placement.signals().publish(&signal);
                }
            }
            Err(error) => tracing::warn!(%error, "actor publication invalidation failed"),
        }
    }
    fn emit_agent_actor_invalidation(&self, project: &Path, owner: &Path) {
        for signal in self
            .placement
            .projects()
            .agent_actor_invalidation_signals(project, owner)
        {
            self.placement.signals().publish(&signal);
        }
    }
    fn person_renamed(&self, project: &Path, space: &Path, from: &str, to: &str) {
        match svode_runtime::navigation::state::rekey_person_in_project(
            Some(project),
            space,
            from,
            to,
        ) {
            Ok(Some(project)) => self
                .placement
                .signals()
                .publish(&Signal::navigation_changed(
                    svode_core::system_path::user_facing_path(&project),
                )),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "navigation state not updated"),
        }
    }
}

impl svode_runtime::routines::host::RoutineDefinitionHost for ClientPlacement {
    fn routine_git(&self) -> &svode_core::git::state::GitRuntime {
        self.placement.git_runtime()
    }
    fn routine_access(&self) -> &svode_core::git::access::RepositoryAccessState {
        self.placement.actor_access()
    }
    fn routine_access_store(&self) -> Result<PathBuf, AppError> {
        Ok(self
            .placement
            .identity()
            .config_dir()
            .join(svode_core::git::access::ACCESS_STORE_FILE))
    }
    fn routine_index(&self) -> &IndexRuntimeState {
        self.placement.projects().index()
    }
    fn routine_stores(&self) -> &svode_core::routines::store_state::RoutineStoreState {
        self.placement.projects().routines().as_ref()
    }
    fn routine_live_evidence(&self) -> svode_core::routines::model::RoutineLiveEvidence {
        self.lifecycle.routine_live_evidence()
    }
    fn defines_only(&self) -> bool {
        !self.authority.is_local()
    }
    fn emit_routine_invalidation(&self, owner: &svode_core::routines::model::ResolvedRoutineOwner) {
        self.placement.signals().publish(&Signal::routine(
            svode_core::routines::model::RoutineInvalidationPayload::from_owner(owner),
        ));
    }
}

impl svode_runtime::mcp::host::McpHost for ClientPlacement {
    fn mcp_config(&self) -> &svode_runtime::mcp::host::McpConfigState {
        self.placement.mcp()
    }
    fn mcp_project(&self, selected: Option<&str>) -> Result<Option<PathBuf>, AppError> {
        if selected.is_none() && !self.authority.is_local() {
            // Paired callers retain the existing exact project-context
            // integration surface, not the new own-device Home intent.
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        Ok(selected.map(PathBuf::from))
    }
    fn emit_mcp_changed(&self) {
        self.placement
            .signals()
            .publish(&Signal::mcp_status_changed());
    }
}

impl ClientPlacement {
    async fn resolve_turn_project(
        &self,
        cwd: &Path,
        project_hint: Option<&Path>,
        session: Option<&SessionKey>,
    ) -> Result<PathBuf, AppError> {
        let origin = if let Some(key) = session {
            let placement = self.placement.clone();
            let key = key.clone();
            let cwd = cwd.to_owned();
            tokio::task::spawn_blocking(move || {
                let project = attributed_project(&placement, &key)?;
                if let Some(project) = &project {
                    // Do not admit execution outside the attributed project.
                    if !cwd.canonicalize().is_ok_and(|cwd| cwd.starts_with(project))
                        || !placement.serves(project)
                    {
                        return Err(outside_project());
                    }
                }
                Ok::<_, AppError>(project)
            })
            .await
            .map_err(|error| AppError::General(error.to_string()))??
        } else {
            None
        };
        let project = if let Some(project) = origin {
            if project_hint.is_some_and(|hint| hint != project) {
                return Err(outside_project());
            }
            project
        } else {
            self.session_project(cwd, project_hint)
                .await?
                .ok_or_else(outside_project)?
        };
        Ok(project)
    }
}

impl AgentHost for ClientPlacement {
    fn queue_caller(&self) -> agent_sessions::queue::QueueCaller {
        agent_sessions::queue::QueueCaller {
            identity: self.source_caller,
            local: self.authority.is_local(),
        }
    }
    fn queue_consumer(&self) -> &str {
        &self.terminal_connection
    }
    fn queue_worker(&self, caller: agent_sessions::queue::QueueCaller) -> Option<Self> {
        if caller.identity.participant_id != self.source_caller.participant_id {
            return None;
        }
        let worker = Self::new(
            self.placement.clone(),
            None,
            self.lifecycle.clone(),
            None,
            if caller.local {
                CallerAuthority::Local
            } else {
                CallerAuthority::OwnerDevice
            },
            caller.identity.device_id.to_string(),
            caller.identity,
        );
        // A server-side queue worker consumes canonical projections itself.
        worker.sessions().enable_delegation(worker.client).ok()?;
        Some(worker)
    }
    fn queue_hold(&self, project: &Path) -> Option<TurnHold> {
        self.placement.projects().hold_repository(project)
    }
    fn queue_version(&self) -> Option<svode_core::git::version_context::VersionWork> {
        let source = self.queue_caller().author(self.identity_host())?;
        Some(self.placement.git_runtime().version_work(source))
    }

    fn identity_host(&self) -> &RuntimeHost {
        self.placement.identity()
    }

    fn sessions(&self) -> &Arc<AgentSessionHost> {
        self.placement.agents()
    }

    fn setup(&self) -> &AgentSetupHost {
        self.placement.setup()
    }

    fn session_catalog(&self) -> AgentSessionCatalog {
        self.placement.catalog()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn routine_catalog_target(
        &self,
        project: &Path,
        target: &svode_runtime::agent_sessions::RoutineCatalogTarget,
        context: Option<&svode_runtime::ChannelCallContext>,
    ) -> Result<
        (
            SessionKey,
            svode_runtime::project_runtime::RoutineCatalogReadSource,
        ),
        AppError,
    > {
        self.verify_routine_catalog_target(project, target, context)
            .await
    }

    fn catalog_terminals(&self) -> Option<Arc<dyn CatalogTerminals>> {
        Some(Arc::new(self.placement.terminals().clone()))
    }

    fn agent_client(&self) -> AgentClientId {
        self.client
    }

    fn activity_stream(&self) -> Option<Stream> {
        None
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn claim_managed_turn(
        &self,
        cwd: &Path,
        project_hint: Option<&Path>,
        agent: &str,
        session: Option<&SessionKey>,
    ) -> Result<
        Option<svode_runtime::agent_sessions::operations_host::ManagedTurnAdmission>,
        RuntimeError,
    > {
        if !self
            .placement
            .projects()
            .supports_managed_agent_tokens(&self.lifecycle)
        {
            return Ok(None);
        }
        let project = self
            .resolve_turn_project(cwd, project_hint, session)
            .await?;
        self.placement
            .projects()
            .admit_managed_ordinary_turn(&self.lifecycle, &project, cwd, agent, session)
            .map(Some)
    }

    async fn claim_turn(
        &self,
        cwd: &Path,
        project_hint: Option<&Path>,
        agent: &str,
        session: Option<&SessionKey>,
    ) -> Result<Option<TurnHold>, AppError> {
        let project = self
            .resolve_turn_project(cwd, project_hint, session)
            .await?;
        let project_lease = self
            .placement
            .projects()
            .hold_repository(&project)
            .ok_or_else(outside_project)?;
        let entry = svode_core::project::registry::find_by_path(
            self.placement.identity().config_dir(),
            &project,
        )?;
        let address = self.placement.identity().local_project_address(entry.id);
        let work = self
            .lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: agent.to_owned(),
                    session: session.cloned(),
                    cwd: cwd.to_owned(),
                },
                Some(address),
            )
            .map_err(|_| AppError::General("The runtime is stopping".into()))?;
        Ok(Some(Arc::new((project_lease, work))))
    }

    async fn prepare_turn(
        &self,
        cwd: &Path,
        mark: Option<svode_agents::turns::TurnMark>,
    ) -> Result<(), AppError> {
        Ok(self.placement.git_service().prepare_turn(cwd, mark).await?)
    }

    async fn repair_catalog_scope(&self, root: &Path) {
        svode_runtime::project_runtime::ProjectHost::repair_scope(&self.placement, root, root)
            .await;
    }

    fn observe_session_rows(&self, sessions: &[AgentSession]) {
        self.placement
            .git_service()
            .observe_terminal_sessions(self.placement.terminals(), sessions);
    }
    async fn begin_terminal_resume(
        &self,
        cwd: &Path,
        pty_id: &str,
        baseline_activity: &str,
    ) -> Result<(), AppError> {
        Ok(self
            .placement
            .git_service()
            .begin_terminal_resume(cwd, pty_id, baseline_activity)
            .await?)
    }
    fn terminal_resume_command_delivered(&self, pty_id: &str) {
        self.placement
            .git_service()
            .terminal_resume_command_delivered(pty_id);
    }
    fn end_terminal_resume(&self, pty_id: &str) {
        self.placement.git_service().observe_terminal(pty_id, None);
    }

    async fn session_project(
        &self,
        cwd: &Path,
        project_hint: Option<&Path>,
    ) -> Result<Option<PathBuf>, AppError> {
        let placement = self.placement.clone();
        let cwd = cwd.to_owned();
        let project_hint = project_hint.map(Path::to_owned);
        tokio::task::spawn_blocking(move || {
            let cwd = cwd.canonicalize()?;
            let project = project_hint
                .or_else(|| placement.projects().project_for_path(&cwd))
                .filter(|project| cwd.starts_with(project) && placement.serves(project))
                .ok_or_else(outside_project)?;
            Ok(Some(project))
        })
        .await
        .map_err(|error| AppError::General(error.to_string()))?
    }

    async fn authorize_session(
        &self,
        session: &SessionKey,
        project: Option<&str>,
    ) -> Result<(), AppError> {
        if self.source_caller.participant_id
            != self.identity_host().identity().owner().participant_id
        {
            return Err(outside_project());
        }
        if !self.sessions().supports_session(self.client, session) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        authorize_session(
            &self.placement,
            session,
            Path::new(project.ok_or_else(outside_project)?),
        )
        .await
    }

    fn resolve_prompt(
        &self,
        parts: Vec<PromptPart>,
        project: Option<&Path>,
    ) -> Result<Vec<PromptPart>, AppError> {
        let root = project.ok_or_else(outside_project)?;
        parts
            .into_iter()
            .map(|part| match part {
                PromptPart::File { path, name } => {
                    let value = path.to_str().ok_or_else(outside_project)?;
                    // Existing local file/folder links are a same-machine
                    // intent, not a managed import or device upload. The
                    // accepting OS-local authority (never the client class)
                    // permits these exact paths. Keep SSH owner-device links
                    // confined to the selected project's portable paths.
                    if self.authority.is_local() && path.is_absolute() {
                        if svode_core::system_path::is_network_path(value)
                            || path
                                .components()
                                .any(|part| part == std::path::Component::ParentDir)
                        {
                            return Err(
                                AgentRuntimeError::FileUnavailable { path: value.into() }.into()
                            );
                        }
                        let part = PromptPart::File { path, name };
                        svode_agents::prompt::check(std::slice::from_ref(&part))?;
                        return Ok(part);
                    }
                    let folder = value.ends_with(['/', '\\']);
                    let relative = value.trim_end_matches(['/', '\\']);
                    let path = if relative == "." {
                        root.canonicalize()?
                    } else {
                        contained_file(root, relative)?
                    };
                    if folder && !path.is_dir() {
                        return Err(AgentRuntimeError::FileUnavailable {
                            path: relative.into(),
                        }
                        .into());
                    }
                    Ok(PromptPart::File { path, name })
                }
                text => Ok(text),
            })
            .collect()
    }
}

fn outside_project() -> AppError {
    AppError::PathNotAccessible("Address is outside the served project".into())
}

pub(super) fn attributed_project(
    placement: &ProjectPlacement,
    key: &SessionKey,
) -> Result<Option<PathBuf>, AppError> {
    let host = placement.identity();
    session_origin_project(host, key)?
        .map(|id| {
            svode_core::project::registry::resolve_id(host.config_dir(), &id)
                .map_err(AppError::from)
                .and_then(|entry| {
                    PathBuf::from(entry.path)
                        .canonicalize()
                        .map_err(AppError::from)
                })
        })
        .transpose()
}

async fn authorize_session(
    placement: &ProjectPlacement,
    key: &SessionKey,
    project: &Path,
) -> Result<(), AppError> {
    let cwd = placement.agents().runtime().session_workdir(key)?;
    let placement = placement.clone();
    let key = key.clone();
    let project = project.to_owned();
    tokio::task::spawn_blocking(move || {
        let authorized = match attributed_project(&placement, &key)? {
            Some(origin) => origin == project,
            // Before the first prompt (draft) there is no durable origin.
            // The explicitly addressed, served project can contain this cwd.
            None => cwd
                .canonicalize()
                .is_ok_and(|cwd| cwd.starts_with(&project)),
        };
        if !authorized || !placement.serves(&project) {
            return Err(AgentRuntimeError::SessionNotFound.into());
        }
        Ok(())
    })
    .await
    .map_err(|error| AppError::General(error.to_string()))?
}

impl ChannelStreamProvider for ProjectPlacement {
    fn open<'a>(
        &'a self,
        caller: &'a Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        query: &'a StreamQuery,
    ) -> futures_util::future::BoxFuture<'a, Result<StreamSource, RuntimeError>> {
        Box::pin(async move {
            let (
                Capability::AgentSessions,
                ResolvedAddress::Project(project),
                StreamQuery::Positioned { object, .. },
            ) = (capability, target, query)
            else {
                return Err(RuntimeError::CapabilityUnavailable);
            };
            if caller.identity().participant_id != self.identity().identity().owner().participant_id
            {
                return Err(RuntimeError::AddressDenied);
            }
            if let Some(object) = object.strip_prefix("queue:") {
                let session: SessionKey =
                    serde_json::from_str(object).map_err(|_| RuntimeError::AddressDenied)?;
                authorize_session(self, &session, project).await?;
                let project =
                    svode_runtime::session_attachments::project_id(self.identity(), project)?;
                return Ok(self.identity().queues().stream(
                    caller.identity().participant_id,
                    &project,
                    &session,
                ));
            }
            let (session, assignment, legacy) = match agent_sessions::ActivityTarget::parse(object)?
            {
                Some(target) => (target.session, target.assignment, false),
                None => (
                    serde_json::from_str(object).map_err(|_| RuntimeError::InvalidParameters {
                        message: "Invalid session stream identifier".into(),
                    })?,
                    None,
                    true,
                ),
            };
            authorize_session(self, &session, project).await?;
            let runtime = self.agents().runtime();
            let subscription = if let Some(id) = &assignment {
                runtime.subscribe_child(&session, id)
            } else if legacy {
                runtime.subscribe_legacy(&session)
            } else {
                runtime.subscribe(&session)
            }
            .map_err(AppError::from)?;
            let snapshot = serde_json::to_value(&subscription.snapshot).map_err(|error| {
                RuntimeError::ResponseEncoding {
                    message: error.to_string(),
                }
            })?;
            let position = subscription.snapshot.seq;
            // Every new subscription starts with the atomic snapshot from
            // the same source as embedded delivery. No replay is kept by the channel.
            let items = futures_util::stream::unfold(
                (
                    Some(PositionedItem::Snapshot {
                        position,
                        value: snapshot,
                    }),
                    subscription.deltas,
                ),
                |(first, mut deltas)| async move {
                    let item = match first {
                        Some(snapshot) => snapshot,
                        None => match deltas.recv().await {
                            Ok(delta) => match serde_json::to_value(&delta) {
                                Ok(value) => PositionedItem::Delta {
                                    position: delta.seq,
                                    value,
                                },
                                Err(_) => PositionedItem::Gap,
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                PositionedItem::Gap
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        },
                    };
                    Some((item, (None, deltas)))
                },
            );
            let project_id =
                svode_runtime::session_attachments::project_id(self.identity(), project)?;
            let attachments = self.identity().session_attachments().clone();
            use futures_util::StreamExt;
            Ok(StreamSource::positioned(items.map(move |mut item| {
                match &mut item {
                    PositionedItem::Snapshot { value, .. }
                    | PositionedItem::Delta { value, .. }
                        if assignment.is_none() =>
                    {
                        attachments.project_history(&project_id, &session, value)
                    }
                    _ => {}
                }
                item
            })))
        })
    }
}

impl svode_runtime::index::IndexHost for ClientPlacement {
    type Claim = Option<svode_runtime::local::ProjectLease>;

    async fn index_claim(&self, project: &Path) -> Result<Self::Claim, AppError> {
        if !self.authority.is_local() {
            return Ok(None);
        }
        // Hold even an already-served local owner across selection of the
        // index runtime: its window may close while the request is in flight.
        let access = self
            .provisioning_access
            .clone()
            .ok_or(AppError::RuntimeCapabilityUnavailable)?;
        let project = project.to_owned();
        tokio::task::spawn_blocking(move || access.claim_metadata(&project).map(Some))
            .await
            .map_err(|e| AppError::General(e.to_string()))?
    }

    fn index_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.placement.projects()
    }
    fn index_short_session_services(
        &self,
    ) -> Option<svode_core::runtime::session::SharedProjectSessionServices> {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        {
            self.authority
                .is_local()
                .then(|| self.placement.short_session_services())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            None
        }
    }
    fn index_files_project_relative(&self) -> bool {
        true
    }
}

impl svode_runtime::spaces::SpaceHost for ClientPlacement {
    fn space_git_runtime(&self) -> &svode_core::git::state::GitRuntime {
        self.placement.git_runtime()
    }

    fn clone_progress(&self, id: Option<&str>, project: &str) -> Result<Option<Stream>, AppError> {
        self.clone_progress.take(id, project)
    }

    async fn download_materialized_space(&self, project: &Path, id: &str) {
        match self
            .placement
            .projects()
            .index()
            .key_for_project_space_id(project, Some(id))
            .await
        {
            Ok(key) => self.placement.download_lfs(key),
            Err(error) => tracing::warn!(%error, "post-clone LFS key resolution failed"),
        }
    }
}

impl svode_runtime::session_attachments::SessionAttachmentHost for ClientPlacement {
    fn attachment_consumer(&self) -> &str {
        &self.terminal_connection
    }
}

impl svode_runtime::attachment_import::AttachmentImportHost for ClientPlacement {
    fn attachment_imports(&self) -> &svode_runtime::attachment_import::AttachmentImports {
        &self.imports
    }
    fn import_consumer(&self) -> &str {
        &self.terminal_connection
    }
    fn import_git(&self) -> &svode_core::git::state::GitRuntime {
        self.placement.git_runtime()
    }
    fn admits_import_project(&self, project: &Path) -> bool {
        self.placement.serves(project)
    }
    fn publish_attachment_signal(&self, signal: &Signal) {
        self.placement.publish_signal(signal);
    }
}

impl svode_runtime::channel::ChannelUploadProvider for ClientPlacement {
    fn receive<'a>(
        &'a self,
        caller: &'a svode_runtime::Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        object: &'a str,
        bytes: svode_runtime::channel::ByteStream,
    ) -> futures_util::future::BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            if !matches!(
                capability,
                Capability::AttachmentImport | Capability::SessionAttachments
            ) {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            let ResolvedAddress::Project(project) = target else {
                return Err(RuntimeError::AddressDenied);
            };
            let project =
                std::fs::canonicalize(project).map_err(|_| RuntimeError::AddressDenied)?;
            if !self.placement.serves(&project) {
                return Err(RuntimeError::AddressDenied);
            }
            if capability == Capability::SessionAttachments {
                let host = self.placement.identity();
                if caller.identity().participant_id != host.identity().owner().participant_id {
                    return Err(RuntimeError::AddressDenied);
                }
                let id = svode_runtime::session_attachments::project_id(host, &project)?;
                return host
                    .session_attachments()
                    .receive(&self.terminal_connection, &id, object, bytes)
                    .await;
            }
            self.imports
                .receive(
                    &self.terminal_connection,
                    &project,
                    object,
                    self.placement.projects().index(),
                    bytes,
                )
                .await
        })
    }
}

impl svode_runtime::content_source::ContentSourceHost for ClientPlacement {
    fn allows_native_paths(&self) -> bool {
        self.authority.is_local()
    }
    fn sources(&self) -> &svode_runtime::content_source::ContentSourceState {
        self.placement.sources()
    }
    fn source_consumer(&self) -> &str {
        &self.terminal_connection
    }
    fn admits_source_project(&self, project: &Path) -> bool {
        self.placement.serves(project)
    }
    fn session_source_owner(&self) -> Option<svode_runtime::agent_sessions::CatalogOwner> {
        let owner =
            svode_runtime::agent_sessions::CatalogOwner::for_host(self.placement.identity());
        (owner.participant_id == self.source_caller.participant_id).then_some(owner)
    }
    async fn web_source_watch(
        &self,
        project: &Path,
        space: &Path,
    ) -> Result<Option<svode_runtime::watcher::WatchLease>, RuntimeError> {
        svode_runtime::watcher::lease_source_watch(
            self.placement.clone(),
            project.to_path_buf(),
            space.to_path_buf(),
        )
        .await
        .map(Some)
        .map_err(RuntimeError::from)
    }
    fn web_source_notifier(
        &self,
        project: &Path,
        _space_id: Option<&str>,
    ) -> Result<svode_runtime::content_source::web::Notify, RuntimeError> {
        let subscriber = self.subscriber.clone();
        let project_path = svode_core::system_path::user_facing_path(project);
        Ok(Arc::new(move |token, invalid| {
            if let Some(subscriber) = &subscriber {
                subscriber.send_owned(&Signal::WebSource {
                    name: "content:web-changed",
                    payload: svode_runtime::signals::WebSourceChange {
                        project_path: project_path.clone(),
                        capability_token: token.into(),
                        invalid,
                    },
                });
            }
        }))
    }
}

impl ChannelStreamProvider for ClientPlacement {
    fn open<'a>(
        &'a self,
        caller: &'a Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        query: &'a StreamQuery,
    ) -> futures_util::future::BoxFuture<'a, Result<StreamSource, RuntimeError>> {
        Box::pin(async move {
            if capability == Capability::Git {
                let (ResolvedAddress::Project(project), StreamQuery::Positioned { object, .. }) =
                    (target, query)
                else {
                    return Err(RuntimeError::AddressDenied);
                };
                if object != "git-transfers" {
                    return Err(RuntimeError::AddressDenied);
                }
                return self
                    .placement
                    .git_service()
                    .transfers()
                    .open_positioned(project);
            }

            if capability == Capability::ContentSource {
                let ResolvedAddress::Project(project) = target else {
                    return Err(RuntimeError::AddressDenied);
                };
                if let StreamQuery::WebResource { object, ticket } = query {
                    let file = self.placement.sources().open_web_resource(
                        &self.terminal_connection,
                        Some(project),
                        object,
                        ticket,
                    )?;
                    let length = file.length();
                    let cancelled = file.cancelled();
                    return Ok(StreamSource::bytes(file, Some(length)).with_cancellation(cancelled));
                }
                let file = match query {
                    StreamQuery::Bytes { object } => {
                        self.placement
                            .sources()
                            .open(&self.terminal_connection, project, object)?
                    }
                    StreamQuery::ByteRange {
                        object,
                        offset,
                        length,
                    } => self.placement.sources().open_range(
                        &self.terminal_connection,
                        project,
                        object,
                        *offset,
                        *length,
                    )?,
                    _ => return Err(RuntimeError::AddressDenied),
                };
                let length = file.length();
                let cancelled = file.cancelled();
                return Ok(StreamSource::bytes(file, Some(length)).with_cancellation(cancelled));
            }

            if capability == Capability::Spaces && matches!(target, ResolvedAddress::Project(_))
                || capability == Capability::ProjectProvisioning
                    && matches!(target, ResolvedAddress::Host)
            {
                return self.clone_progress.open(target, query);
            }
            if capability == Capability::LocalAgentSignIn {
                let (ResolvedAddress::Host, StreamQuery::Positioned { object, after }) =
                    (target, query)
                else {
                    return Err(RuntimeError::AddressDenied);
                };
                if !self.authority.is_local() {
                    return Err(RuntimeError::CapabilityUnavailable);
                }
                let client = svode_runtime::terminal::TerminalClient {
                    connection: self.terminal_connection.clone(),
                    device: self.placement.identity().identity().owner().device_id,
                    name: self.placement.identity().identity().machine.name.clone(),
                };
                return Ok(self
                    .placement
                    .terminals()
                    .open_local_sign_in(client, object, after.unwrap_or(0))?
                    .into_source());
            }
            if capability == Capability::Terminals {
                let (ResolvedAddress::Project(project), StreamQuery::Positioned { object, after }) =
                    (target, query)
                else {
                    return Err(RuntimeError::AddressDenied);
                };
                let identity = self.placement.identity();
                let client = svode_runtime::terminal::TerminalClient {
                    connection: self.terminal_connection.clone(),
                    device: caller.identity().device_id,
                    name: caller
                        .device_name()
                        .unwrap_or(&identity.identity().machine.name)
                        .to_owned(),
                };
                let subscription = svode_runtime::terminal::open_terminal_subscription(
                    self,
                    &svode_core::system_path::user_facing_path(project),
                    object,
                    client,
                    after.unwrap_or(0),
                    // Same-machine active viewers retain the existing local
                    // presentation queue; only their detached tail is bounded.
                    self.authority.is_local(),
                )
                .await?;
                return Ok(subscription.into_source());
            }
            self.placement.open(caller, target, capability, query).await
        })
    }
}

impl svode_runtime::project_removal::ProjectRemovalOperations for ClientPlacement {
    async fn delete_project(
        &self,
        id: String,
        delete_files: Option<bool>,
        host_address: Option<svode_protocol::ProjectAddress>,
    ) -> Result<(), AppError> {
        let address = host_address
            .filter(|address| address.project_id == id)
            .ok_or_else(|| AppError::PathNotAccessible(id.clone()))?;
        self.provisioning_access
            .as_ref()
            .ok_or(AppError::RuntimeCapabilityUnavailable)?
            .remove_project(&self.lifecycle, address, delete_files.unwrap_or(false))
            .await
    }
}

impl svode_runtime::app_process::ProcessControlHost for ClientPlacement {
    fn app_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.placement.projects()
    }

    fn app_process_notifier(&self) -> svode_runtime::apps::process::AppProcessNotification {
        self.placement.app_process_notifier()
    }

    fn allows_local_app_open(&self) -> bool {
        self.authority.is_local()
    }

    async fn admit_process_control(
        &self,
        target: &svode_runtime::app_process::AppProcessTarget,
        action: Option<svode_runtime::apps::control::ProcessControlAction>,
    ) -> Result<svode_runtime::apps::process::AppProcessAdmission, AppError> {
        self.placement
            .admit_process_control(&self.lifecycle, target, action)
            .await
    }
}

impl svode_runtime::variables::host::VariableHost for ClientPlacement {
    fn variables_state(&self) -> &svode_runtime::variables::VariableState {
        self.placement.variables()
    }
    fn variables_config_dir(&self) -> Result<PathBuf, AppError> {
        Ok(self.placement.identity().config_dir().to_owned())
    }
    fn variables_git(&self) -> &svode_core::git::state::GitRuntime {
        self.placement.git_runtime()
    }
    async fn repair_variable_owner(&self, project: &Path, owner: &Path) {
        self.placement
            .git_service()
            .repair_scope_best_effort(project, owner)
            .await;
    }
    fn variable_owner_committed(&self, owner: &Path, repository: &Path) {
        self.placement
            .git_service()
            .deliver_commit(owner, repository);
    }
    fn publish_variable_signal(&self, change: svode_runtime::signals::VariablesChange) {
        self.placement.signals().publish(&Signal::variables(change));
    }
}

impl svode_runtime::storage::host::StorageHost for ClientPlacement {
    fn storage_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.placement.projects()
    }
    fn storage_git_service(&self) -> Arc<svode_runtime::git::service::GitService> {
        self.placement.git_service().clone()
    }
    fn publish_storage_signal(&self, signal: &Signal) {
        self.placement.signals().publish(signal);
    }
}

pub(super) fn notify_navigation(
    signals: &SignalSubscriptions,
    result: Result<Option<PathBuf>, AppError>,
) {
    match result {
        Ok(Some(project)) => signals.publish(&Signal::navigation_changed(
            svode_core::system_path::user_facing_path(&project),
        )),
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "navigation state not updated"),
    }
}

impl svode_runtime::navigation::host::NavigationHost for ClientPlacement {
    type Claim = Option<svode_runtime::local::ProjectLease>;

    async fn navigation_claim(&self, project: &Path) -> Result<Self::Claim, AppError> {
        if !self.authority.is_local() {
            // The paired channel already requires a served project.
            return Ok(None);
        }
        let access = self
            .provisioning_access
            .clone()
            .ok_or(AppError::RuntimeCapabilityUnavailable)?;
        let project = project.to_owned();
        tokio::task::spawn_blocking(move || access.claim_metadata(&project).map(Some))
            .await
            .map_err(|e| AppError::General(e.to_string()))?
    }

    fn navigation_changed(&self, project: &Path) {
        notify_navigation(self.placement.signals(), Ok(Some(project.to_path_buf())));
    }
}

impl svode_runtime::navigation_expansion::NavigationExpansionOperations for ClientPlacement {
    async fn navigation_expanded_paths(
        &self,
        space: String,
        project_path: Option<String>,
    ) -> Result<Vec<String>, AppError> {
        let project = project_path.ok_or(AppError::RuntimeCapabilityUnavailable)?;
        tokio::task::spawn_blocking(move || {
            svode_runtime::navigation::state::expanded_paths_in_project(
                Some(Path::new(&project)),
                Path::new(&space),
            )
        })
        .await
        .map_err(|e| AppError::General(e.to_string()))?
    }

    async fn navigation_save_expanded_paths(
        &self,
        space: String,
        paths: Vec<String>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let project = project_path.ok_or(AppError::RuntimeCapabilityUnavailable)?;
        tokio::task::spawn_blocking(move || {
            svode_runtime::navigation::state::save_expanded_paths_in_project(
                Some(Path::new(&project)),
                Path::new(&space),
                paths,
            )
        })
        .await
        .map_err(|e| AppError::General(e.to_string()))?
    }
}

impl svode_runtime::personal_view::PersonalViewOperations for ClientPlacement {
    async fn personal_view_read(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        project_path: Option<String>,
    ) -> Result<svode_runtime::personal_view::PersonalViewState, AppError> {
        let project = project_path
            .ok_or_else(|| AppError::PathNotAccessible("Missing project address".into()))?;
        let placement = self.placement.clone();
        tokio::task::spawn_blocking(move || {
            svode_runtime::personal_view::read(
                placement.identity(),
                Path::new(&project),
                Path::new(&space),
                &collection_path,
                view_name,
            )
        })
        .await
        .map_err(|e| AppError::General(e.to_string()))?
    }

    async fn personal_view_write(
        &self,
        space: String,
        collection_path: String,
        view_name: String,
        state: Option<serde_json::Value>,
        project_path: Option<String>,
    ) -> Result<svode_runtime::personal_view::PersonalViewState, AppError> {
        let project = project_path
            .ok_or_else(|| AppError::PathNotAccessible("Missing project address".into()))?;
        let target = project.clone();
        let placement = self.placement.clone();
        let (snapshot, changed) = tokio::task::spawn_blocking(move || {
            svode_runtime::personal_view::write(
                placement.identity(),
                Path::new(&target),
                Path::new(&space),
                &collection_path,
                view_name,
                state,
            )
        })
        .await
        .map_err(|e| AppError::General(e.to_string()))??;
        if changed {
            self.placement
                .signals()
                .publish(&Signal::personal_view_changed(project));
        }
        Ok(snapshot)
    }
}

// Provisioning access is independent of the authenticated caller authority.
impl svode_runtime::project_provisioning::ProjectProvisioningOperations for ClientPlacement {
    async fn create_project(
        &self,
        name: String,
        icon: String,
        description: Option<String>,
        path: String,
    ) -> Result<svode_runtime::projects::SpaceInfo, AppError> {
        let path = host_provision_path(&path)?;
        let access = self
            .provisioning_access
            .as_ref()
            .ok_or_else(|| AppError::PathNotAccessible(path.display().to_string()))?;
        access.create_project(name, icon, description, path).await
    }
    async fn project_clone(
        &self,
        url: String,
        target_path: String,
        progress_id: Option<String>,
    ) -> Result<svode_runtime::projects::SpaceInfo, AppError> {
        let path = host_provision_path(&target_path)?;
        let access = self
            .provisioning_access
            .as_ref()
            .ok_or_else(|| AppError::PathNotAccessible(target_path.clone()))?;
        if host_target_exists(&path)? {
            return Err(AppError::FileAlreadyExists(target_path));
        }
        // As on Desktop, clone a repository URL, not a local command/helper.
        if !svode_runtime::project_provisioning::valid_clone_url(&url) {
            return Err(AppError::General("Invalid repository URL".into()));
        }
        let progress = self.clone_progress.take_host(progress_id.as_deref())?;
        let target = svode_runtime::git::credentials::root_clone_target(&target_path, &url)?;
        self.placement
            .git_service()
            .credentials()
            .clear_clone(&self.terminal_connection, &target);
        let result = access
            .clone_project(&url, &path, progress.as_ref(), self.authority)
            .await;
        if matches!(&result, Err(AppError::GitAuthRequired(_))) {
            self.placement
                .git_service()
                .credentials()
                .clone_refused(&self.terminal_connection, target);
        }
        result
    }
    async fn git_credential_plan_clone(
        &self,
        target_path: String,
        remote_url: String,
    ) -> Result<svode_runtime::git::credentials::Plan, AppError> {
        if self.provisioning_access.is_none() {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let target = svode_runtime::git::credentials::root_clone_target(&target_path, &remote_url)?;
        let git = self.placement.git_service();
        git.credentials()
            .plan(
                self.placement.git_runtime().cli()?,
                &self.terminal_connection,
                &self.credential_identity,
                self.placement.identity().identity().machine.name.clone(),
                target,
            )
            .await
    }
    async fn git_credential_save_clone(
        &self,
        target_path: String,
        remote_url: String,
        plan_id: String,
        username: String,
        password: String,
    ) -> Result<(), AppError> {
        if self.provisioning_access.is_none() {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let target = svode_runtime::git::credentials::root_clone_target(&target_path, &remote_url)?;
        let git = self.placement.git_service();
        git.credentials()
            .save(
                self.placement.git_runtime().cli()?,
                &self.terminal_connection,
                &self.credential_identity,
                target,
                &plan_id,
                &username,
                &password,
            )
            .await
    }
    async fn git_credential_check_clone(
        &self,
        target_path: String,
        remote_url: String,
        plan_id: String,
    ) -> Result<svode_runtime::git::credentials::SaveOutcome, AppError> {
        if self.provisioning_access.is_none() {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let target = svode_runtime::git::credentials::root_clone_target(&target_path, &remote_url)?;
        let git = self.placement.git_service();
        git.credentials()
            .check(
                self.placement.git_runtime().cli()?,
                &self.credential_identity,
                target,
                &plan_id,
            )
            .await
    }
    async fn project_target_exists(&self, path: String) -> Result<bool, AppError> {
        let path = host_provision_path(&path)?;
        if self.provisioning_access.is_none() {
            return Err(AppError::PathNotAccessible(path.display().to_string()));
        }
        host_target_exists(&path)
    }
}

fn host_provision_path(path: &str) -> Result<PathBuf, AppError> {
    let target = PathBuf::from(path);
    if !target.is_absolute() || path.contains('\0') {
        return Err(AppError::PathNotAccessible(path.to_owned()));
    }
    Ok(target)
}
fn host_target_exists(path: &Path) -> Result<bool, AppError> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl svode_runtime::terminal::TerminalPlacement for ClientPlacement {
    fn terminal_manager(&self) -> &svode_runtime::terminal::TerminalManager {
        self.placement.terminals()
    }

    fn terminal_host(&self) -> svode_runtime::terminal::TerminalHost {
        let git = self.placement.git_service().clone();
        svode_runtime::terminal::TerminalHost {
            finished: Arc::new(move |id, hold| git.observe_terminal_holding(id, None, hold)),
            ..Default::default()
        }
    }

    fn terminal_identity(&self) -> &RuntimeHost {
        self.placement.identity()
    }
    fn terminal_client(&self) -> svode_runtime::terminal::TerminalClient {
        let identity = self.placement.identity().identity();
        svode_runtime::terminal::TerminalClient {
            connection: self.terminal_connection.clone(),
            device: identity.owner().device_id,
            name: identity.machine.name.clone(),
        }
    }

    async fn terminal_hold(
        &self,
        project: &str,
    ) -> Result<
        (
            Option<svode_runtime::terminal::TerminalProjectHold>,
            Option<svode_runtime::lifecycle::WorkLease>,
        ),
        AppError,
    > {
        let placement = self.placement.clone();
        let lifecycle = self.lifecycle.clone();
        let project = PathBuf::from(project);
        tokio::task::spawn_blocking(move || {
            let project = project.canonicalize()?;
            let claim = placement
                .projects()
                .hold_project(&project)
                .ok_or_else(outside_project)?;
            let entry = svode_core::project::registry::find_by_path(
                placement.identity().config_dir(),
                &project,
            )?;
            let address = placement.identity().local_project_address(entry.id);
            let work = lifecycle
                .admit(Work::Operation {
                    operation: "terminal".into(),
                    address: svode_protocol::RequestAddress::Project { project: address },
                })
                .map_err(|_| {
                    AppError::General("The runtime is stopping or the project is retiring".into())
                })?;
            Ok((
                Some(svode_runtime::terminal::TerminalProjectHold::Standalone(
                    claim,
                )),
                Some(work),
            ))
        })
        .await
        .map_err(|error| AppError::General(error.to_string()))?
    }

    fn allows_device_paths(&self) -> bool {
        self.authority.is_local()
    }
}
