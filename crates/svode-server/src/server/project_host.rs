use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use svode_agents::host::AgentSetupHost;
use svode_agents::host::sessions::AgentSessionHost;
use svode_core::actors::resolver::ActorCatalogState;
use svode_core::git::GitError;
use svode_core::git::access::{
    ACCESS_STORE_FILE, RepositoryAccessObserver, RepositoryAccessSnapshot, RepositoryAccessState,
    RepositoryAccessStatus, local_repository_root,
};
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::cli::GitCli;
use svode_core::git::host::HostFuture;
use svode_core::git::state::GitRuntime;
use svode_core::git::versions::MessageLanguage;
use svode_core::index::IndexKey;
use svode_core::page::nonce::WriteNonceRegistry;
use svode_runtime::agent_sessions::AgentSessionCatalog;
use svode_runtime::error::AppError;
use svode_runtime::git::{GitSignal, service::GitService};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::project_runtime::{ProjectHost, ProjectRuntime};
use svode_runtime::signals::{ProjectSignal, Signal};
use svode_runtime::subscriptions::SignalSubscriptions;
use svode_runtime::watcher::{ByteSourceChanges, ByteSourceObservation, WatchHost};
use tokio::runtime::Handle;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod tool_host;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_runtime::{
    project_runtime::{
        CurrentRoutinePromptRefusal, CurrentRoutinePromptResult, CurrentRoutineTaskOutcome,
        PreparedCurrentRoutineExecution,
    },
    routine_execution::attempt::{RoutineAttemptError, RoutinePromptProducer},
};

/// Internal result of actual accepted prompt transfer to the existing host
/// executor. The observation remains weak and is never a public credential.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "prepared task; not a published server route")
)]
pub(super) enum CurrentRoutineTaskStart<'a> {
    Accepted {
        publication: Box<RoutinePromptProducer>,
        git_key: String,
        completion: tokio::task::JoinHandle<Result<CurrentRoutineTaskOutcome, RoutineAttemptError>>,
    },
    Refused(Box<CurrentRoutinePromptRefusal<'a>>),
}

#[derive(Clone)]
pub(super) struct ProjectPlacement(Arc<Installation>);

struct Installation {
    identity: Arc<RuntimeHost>,
    projects: Arc<ProjectRuntime>,
    repositories: Arc<Repositories>,
    signals: Arc<SignalSubscriptions>,
    git: Arc<GitService>,
    autocommit: AutocommitService,
    nonces: Arc<WriteNonceRegistry>,
    setup: AgentSetupHost,
    variables: svode_runtime::variables::VariableState,
    context: svode_runtime::agent_context::state::AgentContextState,
    sources: svode_runtime::content_source::ContentSourceState,
    mcp: svode_runtime::mcp::host::McpConfigState,
    agents: Arc<AgentSessionHost>,
    terminals: svode_runtime::terminal::TerminalManager,
    catalog: AgentSessionCatalog,
    executor: Handle,
    lifecycle: svode_runtime::lifecycle::Lifecycle,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[path = "project_host_scheduler.rs"]
mod scheduler;

struct Repositories {
    cli: Arc<GitRuntime>,
    access: Arc<RepositoryAccessState>,
    actors: Arc<ActorCatalogState>,
}

impl ProjectPlacement {
    /// Prepare the existing server placement with the elected listener's
    /// owner and one matched startup-protected runtime/lifecycle.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn prepared_startup_recovery(
        listener: &svode_runtime::local::LocalListener,
        identity: Arc<RuntimeHost>,
        data: &Path,
        guarantees: svode_runtime::lifecycle::Guarantees,
    ) -> Result<
        (Self, svode_runtime::lifecycle::Lifecycle),
        svode_runtime::local::ProjectStartupError,
    > {
        let (projects, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            identity.clone(),
            listener.owner().clone(),
            guarantees,
        )?;
        let placement = Self::compose(identity, data, projects, lifecycle.clone());
        Ok((placement, lifecycle))
    }

    /// Initial registration and explicit recheck share the same live project owner.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn recover_prepared_startup(
        &self,
    ) -> Result<
        svode_runtime::project_runtime::StartupRecoveryReport,
        svode_runtime::local::ProjectStartupError,
    > {
        self.projects().refresh_project_catalogue().await
    }

    /// Prepared, neutral current source selection for this exact protected
    /// placement. Not exposed by the production server operation registry.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "actual protected dispatch follows in later slices"
        )
    )]
    pub(super) async fn preflight_current_routine(
        &self,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        request: svode_runtime::project_runtime::CurrentRoutineDispatchRequest<'_>,
    ) -> Result<
        svode_runtime::project_runtime::CurrentRoutineDispatch,
        svode_runtime::project_runtime::CurrentRoutinePreflightError,
    > {
        self.projects()
            .preflight_current_routine(
                &self.0.lifecycle,
                self.git_runtime(),
                self.actor_access(),
                self.setup(),
                address,
                descriptor,
                request,
            )
            .await
    }

    /// Actual protected neutral automatic coordination selection for the
    /// elected placement; not a scheduler tick or operation registry entry.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "prepared automatic admission follows later")
    )]
    pub(super) async fn prepare_current_automatic_intent(
        &self,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        request: svode_runtime::project_runtime::CurrentAutomaticRoutineRequest<'_>,
    ) -> Result<
        svode_runtime::project_runtime::PreparedCurrentAutomaticDispatch,
        svode_runtime::project_runtime::CurrentRoutinePreflightError,
    > {
        self.projects()
            .prepare_current_automatic_intent(
                &self.0.lifecycle,
                self.git_runtime(),
                self.actor_access(),
                self.setup(),
                address,
                descriptor,
                request,
            )
            .await
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn service_automation_approved(
        &self,
        address: &svode_runtime::identity::ProjectAddress,
    ) -> bool {
        #[cfg(unix)]
        {
            super::service::Config::read(self.identity().config_dir()).is_ok_and(|config| {
                config.enabled() && config.projects.contains(&address.project_id)
            })
        }
        #[cfg(windows)]
        {
            let _ = address;
            false
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn invalidate_routine(&self, owner: &svode_core::routines::model::ResolvedRoutineOwner) {
        self.publish_signal(&Signal::routine(
            svode_core::routines::model::RoutineInvalidationPayload::from_owner(owner),
        ));
    }

    /// Actual automatic ACP dispatch at this elected accepting placement.
    /// This prepared path is not a scheduler tick or published route.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn prepare_current_automatic_acp_dispatch<'a>(
        &'a self,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        request: svode_runtime::project_runtime::CurrentAutomaticRoutineRequest<'_>,
    ) -> Result<
        svode_runtime::project_runtime::PreparedCurrentAutomaticAcpDispatch<'a>,
        svode_runtime::project_runtime::CurrentAutomaticDispatchError,
    > {
        Box::pin(self.0.projects.prepare_current_automatic_acp_dispatch(
            &self.0.lifecycle,
            self.git_service(),
            self.actor_access(),
            self.setup(),
            self.agents(),
            &|owner| self.invalidate_routine(owner),
            address,
            descriptor,
            request,
            &|| self.service_automation_approved(address),
        ))
        .await
    }

    /// Actual automatic property handoff at this elected placement,
    /// before the existing one-use Page action permit or any mutation.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn prepare_current_automatic_property_dispatch<'a>(
        &'a self,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        request: svode_runtime::project_runtime::CurrentAutomaticRoutineRequest<'_>,
    ) -> Result<
        svode_runtime::project_runtime::PreparedCurrentAutomaticPropertyDispatch<'a>,
        svode_runtime::project_runtime::CurrentAutomaticDispatchError,
    > {
        Box::pin(self.projects().prepare_current_automatic_property_dispatch(
            &self.0.lifecycle,
            self.git_runtime(),
            self.actor_access(),
            self.setup(),
            address,
            descriptor,
            request,
            &|| self.service_automation_approved(address),
        ))
        .await
    }

    /// Consume the actual original current property action through this
    /// placement's existing nonce, index, Git and discovery owners.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn execute_current_property_dispatch(
        &self,
        handoff: Box<
            svode_runtime::routine_execution::property_action::AdmittedPreparedPropertyExecution<
                '_,
            >,
        >,
    ) -> Result<
        svode_core::routines::model::RoutineRunTerminalStatus,
        svode_runtime::routine_execution::property_action::PropertyActionError,
    > {
        let (status, invalidation) = Box::pin(self.projects().execute_current_property_action(
            handoff,
            self.git_service(),
            self.write_nonces(),
        ))
        .await?;
        self.publish_signal(&Signal::routine(invalidation));
        Ok(status)
    }

    /// Prepared manual dispatch with this elected placement's actual
    /// accepting caller, current source owner and agent runtime. The
    /// returned scope is not a completed prompt or public dispatch result.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn prepare_current_manual_dispatch<'a>(
        &'a self,
        caller: &svode_runtime::Connection,
        operation: svode_runtime::channel::OperationKey,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: Option<&str>,
        confirmed_previous_run_id: Option<&str>,
    ) -> Result<
        svode_runtime::project_runtime::PreparedCurrentManualDispatch<'a>,
        svode_runtime::project_runtime::CurrentManualDispatchError,
    > {
        Box::pin(self.0.projects.prepare_current_manual_dispatch(
            &self.0.lifecycle,
            self.git_service(),
            self.actor_access(),
            self.setup(),
            self.agents(),
            &|owner| self.invalidate_routine(owner),
            caller,
            operation,
            address,
            descriptor,
            routine_id,
            expected_fingerprint,
            confirmed_previous_run_id,
        ))
        .await
    }

    /// Prepared local Agent manual Routine dispatch over the single protected
    /// manual Routine dispatcher (existing Desktop MCP `run_routine` parity).
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn prepare_current_agent_manual_dispatch<'a>(
        &'a self,
        request: &svode_runtime::project_sessions::AdmittedLocalMcpRequest,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        routine_id: &str,
        expected_fingerprint: &str,
    ) -> Result<
        svode_runtime::project_runtime::PreparedCurrentManualDispatch<'a>,
        svode_runtime::project_runtime::CurrentManualDispatchError,
    > {
        Box::pin(self.0.projects.prepare_current_agent_manual_dispatch(
            &self.0.lifecycle,
            self.git_service(),
            self.actor_access(),
            self.setup(),
            self.agents(),
            &|owner| self.invalidate_routine(owner),
            request,
            descriptor,
            routine_id,
            expected_fingerprint,
        ))
        .await
    }

    /// Prepared read-only history lookup on the actual local Interface.
    /// No production operation registry entry or dispatch retry.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "prepared key readback; no published route")
    )]
    pub(super) async fn read_current_manual_run_by_key(
        &self,
        caller: &svode_runtime::Connection,
        operation: svode_runtime::channel::OperationKey,
        address: &svode_runtime::identity::ProjectAddress,
        descriptor: &svode_core::routines::model::RoutineOwnerDescriptor,
        routine_id: &str,
    ) -> Result<
        Option<svode_core::routines::model::RoutineRunRecord>,
        svode_runtime::project_runtime::CurrentManualDispatchError,
    > {
        self.projects()
            .read_current_manual_run_by_key(
                &self.0.lifecycle,
                caller,
                operation,
                address,
                descriptor,
                routine_id,
            )
            .await
    }

    /// Consume the original prepared scope of this exact placement. At
    /// actual acceptance, transfer the lifetime-free handoff to its own
    /// executor in the same continuation, without another await or Work.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn start_current_routine_task<'a>(
        &self,
        handoff: Box<PreparedCurrentRoutineExecution<'a>>,
    ) -> Result<CurrentRoutineTaskStart<'a>, RoutineAttemptError> {
        if !handoff.belongs_to_placement(
            &self.0.projects,
            &self.0.lifecycle,
            self.git_service(),
            self.actor_access(),
            self.setup(),
        ) {
            return Err(RoutineAttemptError::WrongScope);
        }
        let invalidation =
            svode_core::routines::model::RoutineInvalidationPayload::from_owner(handoff.owner());
        let mut publication = None;
        match handoff
            .accept_prompt(|producer| {
                publication = Some(producer);
                Ok(())
            })
            .await
        {
            CurrentRoutinePromptResult::Accepted(accepted) => {
                let publication = publication.expect("actual accepted prompt publication");
                let git_key = accepted.git_key().to_owned();
                self.publish_signal(&Signal::routine(invalidation.clone()));
                let placement = self.clone();
                let completion = self.executor().spawn(async move {
                    let result = accepted.follow_terminal().await;
                    placement.publish_signal(&Signal::routine(invalidation));
                    result
                });
                Ok(CurrentRoutineTaskStart::Accepted {
                    publication: Box::new(publication),
                    git_key,
                    completion,
                })
            }
            CurrentRoutinePromptResult::Refused(refusal) => {
                self.publish_signal(&Signal::routine(invalidation));
                Ok(CurrentRoutineTaskStart::Refused(refusal))
            }
        }
    }

    /// Explicit retained receipt settlement only for an exact observation
    /// Prepared short-owner composition with this placement's actual
    /// existing operational handles; Work admission follows separately.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn prepare_local_mcp_request(
        &self,
        claim: svode_runtime::project_runtime::PreparedLocalMcpClaim,
    ) -> Result<
        svode_runtime::project_sessions::PreparedLocalMcpRequest,
        svode_runtime::project_sessions::ProtectedSessionError,
    > {
        self.projects()
            .prepare_local_mcp_request(claim, self.short_session_services())
            .await
    }

    /// In-process admission to this same placement's ordinary Lifecycle
    /// Work. The prepared Agent route binds the exact caller separately.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn admit_local_mcp_request(
        &self,
        request: svode_runtime::project_sessions::PreparedLocalMcpRequest,
    ) -> Result<
        svode_runtime::project_sessions::AdmittedLocalMcpRequest,
        svode_runtime::project_sessions::ProtectedSessionError,
    > {
        self.projects()
            .admit_local_mcp_request(&self.0.lifecycle, request, self.short_session_services())
            .await
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn short_session_services(
        &self,
    ) -> svode_core::runtime::session::SharedProjectSessionServices {
        svode_core::runtime::session::SharedProjectSessionServices {
            git: self.0.repositories.cli.clone(),
            access: self.0.repositories.access.clone(),
            actors: self.0.repositories.actors.clone(),
            nonces: self.0.nonces.clone(),
            access_store: self.identity().config_dir().join(ACCESS_STORE_FILE),
        }
    }

    fn compose(
        identity: Arc<RuntimeHost>,
        data: &Path,
        projects: ProjectRuntime,
        lifecycle: svode_runtime::lifecycle::Lifecycle,
    ) -> Self {
        let executor = Handle::current();
        let setup = AgentSetupHost::new(data, identity.config_dir().to_path_buf());
        if let Err(error) = setup.seed_default_agent() {
            tracing::warn!(%error, "could not seed the default agent on the host");
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let managed = projects.supports_managed_agent_tokens(&lifecycle);
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let managed = false;
        let agents = Arc::new(if managed {
            AgentSessionHost::for_managed_installation(data, setup.clone(), executor.clone())
        } else {
            AgentSessionHost::for_installation(data, setup.clone(), executor.clone())
        });
        let terminals = svode_runtime::terminal::TerminalManager::new_with_managed_connections(
            agents.runtime().writers(),
            managed,
        );
        let catalog = AgentSessionCatalog::new().for_host(&identity);
        let projects = Arc::new(projects);
        let signals = Arc::new(SignalSubscriptions::default());
        let enabled_signals = signals.clone();
        setup.on_enabled_changed(move || {
            enabled_signals.publish(&Signal::DeviceAgents(
                svode_runtime::signals::DeviceAgentSignal::EnabledChanged(()),
            ));
        });
        let repositories = Arc::new(Repositories {
            cli: Arc::new(GitRuntime::new()),
            access: Arc::new(RepositoryAccessState::with_observer(signals.clone())),
            actors: Arc::new(ActorCatalogState::new()),
        });
        Self(Arc::new_cyclic(|installation| {
            let git = Arc::new(GitService::new(
                repositories.cli.clone(),
                GitPlacement {
                    installation: installation.clone(),
                    projects: projects.clone(),
                },
                executor.clone(),
                identity.config_dir(),
            ));
            agents.runtime().observe_turns(git.clone());
            let weak = installation.clone();
            agents.runtime().retain_background_work(move |key, cwd| {
                let placement = ProjectPlacement(weak.upgrade()?);
                let root = super::connection::attributed_project(&placement, key)
                    .ok()?
                    .or_else(|| placement.projects().project_for_path(cwd))?;
                if !cwd.starts_with(&root) || !placement.serves(&root) {
                    return None;
                }
                let claim = placement.projects().hold_project(&root)?;
                let id =
                    svode_runtime::session_attachments::project_id(placement.identity(), &root)
                        .ok()?;
                let work = placement
                    .0
                    .lifecycle
                    .admit(svode_runtime::lifecycle::Work::Operation {
                        operation: "agent_runtime_activity".into(),
                        address: svode_runtime::channel::RequestAddress::Project {
                            project: placement.identity().local_project_address(id),
                        },
                    })
                    .ok()?;
                Some(Arc::new((claim, work)))
            });
            Installation {
                identity,
                projects,
                signals,
                repositories,
                autocommit: git.autocommit(),
                git,
                nonces: Arc::new(WriteNonceRegistry::default()),
                setup,
                variables: Default::default(),
                context: svode_runtime::agent_context::state::AgentContextState::new(),
                sources: Default::default(),
                mcp: svode_runtime::mcp::host::McpConfigState::for_server_agent_config(managed),
                agents,
                terminals,
                catalog,
                executor,
                lifecycle,
            }
        }))
    }

    pub(super) fn identity(&self) -> &RuntimeHost {
        &self.0.identity
    }

    pub(super) fn runtime_handle(&self) -> Arc<RuntimeHost> {
        self.0.identity.clone()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn with_local_mcp_active_context(
        &self,
        registry: svode_runtime::ChannelRegistry,
        caller: &svode_runtime::Connection,
    ) -> svode_runtime::ChannelRegistry {
        registry.with_local_mcp_active_context(
            self.runtime_handle(),
            self.0.projects.clone(),
            caller,
        )
    }

    pub(super) fn projects(&self) -> &ProjectRuntime {
        &self.0.projects
    }

    pub(super) fn signals(&self) -> &Arc<SignalSubscriptions> {
        &self.0.signals
    }

    pub(super) fn agents(&self) -> &Arc<AgentSessionHost> {
        &self.0.agents
    }

    pub(super) fn terminals(&self) -> &svode_runtime::terminal::TerminalManager {
        &self.0.terminals
    }

    pub(super) fn sources(&self) -> &svode_runtime::content_source::ContentSourceState {
        &self.0.sources
    }

    pub(super) fn context(&self) -> &svode_runtime::agent_context::state::AgentContextState {
        &self.0.context
    }

    pub(super) fn mcp(&self) -> &svode_runtime::mcp::host::McpConfigState {
        &self.0.mcp
    }

    pub(super) fn setup(&self) -> &AgentSetupHost {
        &self.0.setup
    }

    pub(super) fn catalog(&self) -> AgentSessionCatalog {
        self.0.catalog.clone()
    }

    pub(super) fn actor_catalog(&self) -> &ActorCatalogState {
        &self.0.repositories.actors
    }

    pub(super) fn actor_access(&self) -> &RepositoryAccessState {
        &self.0.repositories.access
    }

    pub(super) fn variables(&self) -> &svode_runtime::variables::VariableState {
        &self.0.variables
    }

    pub(super) fn git_service(&self) -> &Arc<GitService> {
        &self.0.git
    }

    pub(super) fn download_lfs(&self, key: IndexKey) {
        let Ok(lease) = self.admit_runtime_work(key.project(), "background_lfs_download") else {
            return;
        };
        let placement = self.clone();
        self.executor().spawn(async move {
            let _lease = lease;
            let runtime = placement.projects();
            runtime
                .storage()
                .download_missing(
                    runtime.index(),
                    placement.git_runtime(),
                    placement.git_service().clone(),
                    key,
                    &|signal| placement.publish_signal(signal),
                )
                .await;
        });
    }

    fn refresh_unsent_lfs(&self, repository: &Path) {
        let placement = self.clone();
        let repository = repository.to_path_buf();
        self.executor().spawn(async move {
            let runtime = placement.projects();
            // Resolve the repository in the serving index before admitting a job.
            let Some(key) = runtime.index().key_for_space_dir(&repository).await else {
                return;
            };
            let Ok(lease) = placement.admit_runtime_work(key.project(), "background_lfs_unsent")
            else {
                return;
            };
            let _lease = lease;
            runtime
                .storage()
                .refresh_repository_unsent(
                    runtime.index(),
                    placement.git_runtime(),
                    &repository,
                    &|signal| placement.publish_signal(signal),
                )
                .await;
        });
    }

    pub(super) fn git_runtime_handle(&self) -> Arc<GitRuntime> {
        self.0.repositories.cli.clone()
    }

    pub(super) fn git_runtime(&self) -> &GitRuntime {
        &self.0.repositories.cli
    }

    pub(super) fn autocommit(&self) -> &AutocommitService {
        &self.0.autocommit
    }

    pub(super) fn executor(&self) -> &Handle {
        &self.0.executor
    }

    pub(super) fn follow_agents(&self) {
        self.0
            .catalog
            .follow_acp_changes(self.executor(), self.agents());
    }

    pub(super) async fn shutdown(&self) -> Result<(), &'static str> {
        // Signal retained Apps at true runtime stop, before the waiting
        // steps. A client disconnect never calls this path.
        self.projects().apps().kill_all();
        let terminals = self.terminals().clone();
        let _ = tokio::task::spawn_blocking(move || terminals.kill_all()).await;
        self.agents().shutdown().await;
        let settlement = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.0.lifecycle.drain_routine_turns(),
        )
        .await;
        self.0.git.close_on_quit().await;
        self.projects().close_all(self).await;
        settlement.map_err(|_| "Could not verify Routine settlement during shutdown")
    }

    pub(super) fn app_process_notifier(
        &self,
    ) -> svode_runtime::apps::process::AppProcessNotification {
        let signals = self.signals().clone();
        Arc::new(move |project, owner| {
            if let Some(signal) = Signal::app_process(project, owner) {
                signals.publish(&signal);
            }
        })
    }

    pub(super) async fn admit_process_control(
        &self,
        lifecycle: &svode_runtime::lifecycle::Lifecycle,
        target: &svode_runtime::app_process::AppProcessTarget,
        action: Option<svode_runtime::apps::control::ProcessControlAction>,
    ) -> Result<svode_runtime::apps::process::AppProcessAdmission, AppError> {
        use svode_runtime::apps::control::ProcessControlAction;
        use svode_runtime::lifecycle::Work;
        // The channel already resolved the exact issued project, not a
        // client-supplied filesystem path. The work lease additionally
        // fences retirement, idle exit and update for the process lifetime.
        if !self.serves(&target.project_path)
            && (!matches!(action, None | Some(ProcessControlAction::Stop))
                || !self
                    .projects()
                    .apps()
                    .retained_app(&target.project_path, &target.owner_path))
        {
            return Err(AppError::AppProjectNotOpen);
        }
        let work = if matches!(
            action,
            Some(
                ProcessControlAction::Start
                    | ProcessControlAction::Restart
                    | ProcessControlAction::RerunSetup
            )
        ) {
            let entry = svode_core::project::registry::find_by_path(
                self.identity().config_dir(),
                &target.project_path,
            )?;
            let project = self.identity().local_project_address(entry.id);
            let relative = target
                .owner_path
                .strip_prefix(&target.project_path)
                .map_err(|_| {
                    AppError::PathNotAccessible("App owner is outside the project".into())
                })?;
            let owner = svode_core::git::path::path_to_repo_path(
                relative,
                svode_core::git::path::RootMode::Allow,
            )?;
            // The existing work list shows the exact App within its Project.
            // No second background manager or connection-owned process lease.
            Some(Arc::new(
                lifecycle
                    .admit(Work::Operation {
                        operation: format!("app_process: {owner}"),
                        address: svode_runtime::channel::RequestAddress::Space {
                            project,
                            space_id: target.space_id.clone(),
                        },
                    })
                    .map_err(|_| AppError::AppProjectNotOpen)?,
            ))
        } else {
            None
        };
        self.projects()
            .admit_app_process(
                &target.project_path,
                target.space_id.as_deref(),
                &target.owner_path,
                || self.serves(&target.project_path),
                work,
                self.app_process_notifier(),
            )
            .await
    }

    pub(super) fn serves(&self, path: &Path) -> bool {
        path.canonicalize().is_ok_and(|path| {
            self.projects().owns_project(&path)
                && self.projects().project_for_path(&path).as_ref() == Some(&path)
                && self.projects().startup_allows_path(&path)
        })
    }

    pub(super) fn admit_runtime_work(
        &self,
        project: &Path,
        operation: &str,
    ) -> Result<Option<svode_runtime::lifecycle::WorkLease>, svode_runtime::RuntimeError> {
        use svode_runtime::RuntimeError;
        let entry =
            svode_core::project::registry::find_by_path(self.identity().config_dir(), project)
                .map_err(|_| RuntimeError::AddressDenied)?;
        let address = self.identity().local_project_address(entry.id);
        self.0
            .lifecycle
            .admit_project_maintenance(address, operation)
            .map(Some)
    }

    pub(super) async fn authorize_repository(
        &self,
        path: &Path,
    ) -> Result<RepositoryAccessSnapshot, GitError> {
        let cli = self.0.repositories.cli.require_cli()?;
        let store = self.identity().config_dir().join(ACCESS_STORE_FILE);
        self.0
            .repositories
            .access
            .require_mutation(&cli, path, &store)
            .await
    }

    pub(super) async fn repository_access(
        &self,
        path: &Path,
    ) -> Result<RepositoryAccessSnapshot, AppError> {
        let cli = self.watch_git_cli()?;
        let store = self.identity().config_dir().join(ACCESS_STORE_FILE);
        Ok(self
            .0
            .repositories
            .access
            .snapshot(&cli, path, &store)
            .await?)
    }

    pub(super) async fn verify_access(
        &self,
        path: &Path,
        automatic: bool,
    ) -> Result<RepositoryAccessSnapshot, AppError> {
        let cli = self.watch_git_cli()?;
        let store = self.identity().config_dir().join(ACCESS_STORE_FILE);
        let snapshot = svode_runtime::git::access::verify_requested(
            &self.0.repositories.access,
            &cli,
            path,
            &store,
            automatic,
            |id| self.signals().publication_changed(id),
        )
        .await?;
        if !automatic
            && matches!(
                snapshot.status,
                RepositoryAccessStatus::Local | RepositoryAccessStatus::Writable
            )
            && let Ok(root) = local_repository_root(path)
        {
            self.invalidate_actors(&root);
        }
        Ok(snapshot)
    }

    fn invalidate_actors(&self, repository: &Path) {
        match self.actor_catalog().mark_repository_dirty(repository) {
            Ok(evidence) => {
                for signal in self
                    .projects()
                    .actor_invalidation_signals(repository, evidence)
                {
                    self.publish_signal(&signal);
                }
            }
            Err(error) => tracing::warn!(%error, "actor observation invalidation failed"),
        }
    }
}

impl ProjectHost for ProjectPlacement {
    fn retire_web_sources(&self, project: &Path) {
        self.sources().retire_web_project(project);
    }

    fn git(&self) -> Option<&GitService> {
        Some(&self.0.git)
    }

    async fn repair_project(&self, project: &Path) {
        self.0.git.repair_project(project).await;
    }

    async fn repair_scope(&self, project: &Path, dir: &Path) {
        self.0.git.repair_scope_best_effort(project, dir).await;
    }

    async fn release_index_keys(&self, keys: Vec<IndexKey>) {
        self.projects().storage().release_keys(keys).await;
    }

    async fn space_unready(&self, key: IndexKey) {
        self.projects()
            .storage()
            .set_lfs_state_with(
                &|signal| self.publish_signal(signal),
                &key,
                svode_core::storage::lfs::LfsState::NotApplicable,
            )
            .await;
    }

    fn publish(&self, signal: ProjectSignal) {
        self.publish_signal(&Signal::Project(signal));
    }

    fn admit_index_work(
        &self,
        project: &Path,
    ) -> Result<Option<svode_runtime::lifecycle::WorkLease>, svode_runtime::RuntimeError> {
        self.admit_runtime_work(project, "background_index")
    }

    fn commit_creations(&self, project: &Path) {
        let hold = self.projects().hold_repository(project);
        let placement = self.clone();
        let project = project.to_path_buf();
        self.executor().spawn(async move {
            let _hold = hold;
            placement
                .0
                .git
                .commit_space_creations(placement.autocommit(), &project)
                .await;
        });
    }
}

impl WatchHost for ProjectPlacement {
    fn project_runtime(&self) -> &ProjectRuntime {
        self.projects()
    }

    fn write_nonces(&self) -> &WriteNonceRegistry {
        &self.0.nonces
    }

    fn actor_catalog(&self) -> &ActorCatalogState {
        &self.0.repositories.actors
    }

    fn watch_git_cli(&self) -> Result<GitCli, AppError> {
        Ok(self.0.repositories.cli.require_cli()?)
    }

    fn publish_signal(&self, signal: &Signal) {
        self.signals().publish(signal);
    }

    fn context_targets(&self, path: &Path) -> Vec<(String, String)> {
        self.context().targets_observing_project_path(path)
    }

    fn has_byte_sources(&self) -> bool {
        self.sources().has_web_sources()
    }
    fn collect_byte_source_changes(
        &self,
        observation: ByteSourceObservation<'_>,
        changes: &mut ByteSourceChanges,
    ) {
        self.sources().collect_web_changes(observation, changes);
    }
    fn publish_byte_source_changes(&self, changes: ByteSourceChanges) {
        self.sources().publish_web_changes(changes);
    }
}

struct GitPlacement {
    installation: Weak<Installation>,
    projects: Arc<ProjectRuntime>,
}

impl GitPlacement {
    fn placement(&self) -> Option<ProjectPlacement> {
        self.installation.upgrade().map(ProjectPlacement)
    }
}

impl svode_runtime::git::service::GitEffects for GitPlacement {
    fn message_language(&self) -> MessageLanguage {
        self.placement()
            .map(|placement| {
                svode_runtime::git::message_language(placement.identity().config_dir())
            })
            .unwrap_or_default()
    }

    fn client_visible(&self, _client: &str) -> bool {
        // Channel observers enter the common rhythm on open/focus and leave
        // on blur/connection close; there is no local WebView to query.
        true
    }

    fn project_runtime(&self) -> &ProjectRuntime {
        &self.projects
    }

    fn admit_background_work(
        &self,
        repo: &Path,
        operation: &str,
    ) -> Result<Option<svode_runtime::lifecycle::WorkLease>, svode_runtime::RuntimeError> {
        use svode_runtime::RuntimeError;
        let placement = self.placement().ok_or(RuntimeError::RuntimeUnavailable)?;
        let project = self
            .projects
            .project_for_path(repo)
            .ok_or(RuntimeError::AddressDenied)?;
        placement.admit_runtime_work(&project, operation)
    }

    fn background_project_boundary(&self, repo: &Path) -> Option<PathBuf> {
        self.projects.project_for_path(repo)
    }

    fn signal(&self, signal: GitSignal) {
        if let Some(placement) = self.placement() {
            placement.publish_signal(&Signal::Git(signal));
        }
    }

    fn authorize_repository<'a>(
        &'a self,
        repository: &'a Path,
    ) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(async move {
            let placement = self
                .placement()
                .ok_or_else(|| GitError::General("Runtime closed".into()))?;
            if self.projects.claimed_project_for_path(repository).is_none() {
                return Err(GitError::PathNotAccessible(
                    "Repository is outside this runtime's served project".into(),
                ));
            }
            placement.authorize_repository(repository).await.map(|_| ())
        })
    }

    fn invalidate_repository_access<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            if let Some(placement) = self.placement() {
                match placement
                    .0
                    .repositories
                    .access
                    .invalidate(cli, repository)
                    .await
                {
                    Ok(id) => placement.signals().publication_changed(&id),
                    Err(error) => tracing::warn!(%error, "repository access invalidation failed"),
                }
            }
        })
    }

    fn record_write_evidence<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            if let Some(placement) = self.placement() {
                let store = placement.identity().config_dir().join(ACCESS_STORE_FILE);
                match placement
                    .0
                    .repositories
                    .access
                    .record_writable_evidence(cli, repository, &store)
                    .await
                {
                    Ok(snapshot) => placement
                        .signals()
                        .publication_changed(&snapshot.repository_id),
                    Err(error) => {
                        tracing::warn!(%error, "repository write evidence was not recorded")
                    }
                }
            }
        })
    }

    fn refresh_synced_repository<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let Some(placement) = self.placement() else {
                return;
            };
            self.record_write_evidence(cli, repository).await;
            let projects = placement.projects();
            if let Some(key) = projects.index().key_for_space_dir(repository).await {
                let changed = svode_core::git::ops::diff_after_pull(cli, repository)
                    .await
                    .unwrap_or_default();
                if let IndexKey::Root(project) = &key
                    && let Err(error) = projects.refresh_after_root_pull(&placement, project).await
                {
                    tracing::warn!(%error, "root Spaces were not refreshed after sync");
                }
                if let Err(error) = projects.repair_space(&key).await {
                    tracing::warn!(%error, "repository index was not refreshed after sync");
                }
                projects
                    .index()
                    .invalidate_project_backlinks(key.project())
                    .await;
                for signal in
                    svode_runtime::git::post_sync::signals(projects, &key, repository, &changed)
                        .await
                {
                    placement.publish_signal(&signal);
                }
                if !cli.file_server_unreachable(repository) {
                    placement.download_lfs(key);
                }
            }
            placement.invalidate_actors(repository);
        })
    }

    fn invalidate_actor_space<'a>(&'a self, space: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let Some(placement) = self.placement() else {
                return;
            };
            if let Ok(repository) = local_repository_root(space) {
                placement.invalidate_actors(&repository);
            }
        })
    }

    fn invalidate_committed_actors(&self, repository: &Path) {
        if let Some(placement) = self.placement() {
            placement.invalidate_actors(repository);
        }
    }

    fn refresh_unsent_lfs(&self, repository: &Path) {
        if let Some(placement) = self.placement() {
            placement.refresh_unsent_lfs(repository);
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "project_host_tests.rs"]
mod tests;
#[cfg(all(test, windows))]
#[path = "project_host_windows_protected_tests.rs"]
mod windows_protected_tests;
